use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::watch;

use super::dns::{collect_manifest_dns_hosts, prewarm_hosts_with};
use super::manifest::IPC_ENVELOPE_OVERHEAD_BYTES;
use super::*;
use crate::db::Db;
use crate::mpv::manifest_cache::MANIFEST_CACHE_MAX_TTL;
use crate::mpv::{PlayerBackend, DEFAULT_YTDL_FORMAT};
use crate::yt::{YtDlpResolver, SETTING_QUALITY_FORMAT};

fn sample_ytdlp_json(video_url: &str, audio_url: Option<&str>) -> Vec<u8> {
    let mut requested = vec![json!({
        "url": video_url,
        "vcodec": "av01.0.08M.08",
        "acodec": "none",
        "ext": "mp4",
        "protocol": "https",
        "width": 1920,
        "height": 1080,
        "fps": 60.0,
        "http_headers": { "User-Agent": "Mozilla/5.0" }
    })];
    if let Some(aurl) = audio_url {
        requested.push(json!({
            "url": aurl,
            "vcodec": "none",
            "acodec": "opus",
            "ext": "webm",
            "protocol": "https",
            "http_headers": { "User-Agent": "Mozilla/5.0" }
        }));
    }
    serde_json::to_vec(&json!({
        "title": "Sample Video",
        "duration": 180.5,
        "requested_formats": requested,
        "formats": [{"format_id": "ignored-huge-list"}],
        "description": "ignored",
        "subtitles": {},
        "automatic_captions": {}
    }))
    .unwrap()
}

#[test]
fn security_rejects_non_https_in_prod_and_allows_http_only_in_test_hook() {
    let http_json = sample_ytdlp_json("http://127.0.0.1:8080/v.mp4", None);
    let now = Instant::now();
    assert!(matches!(
        parse_ytdlp_manifest_bytes(&http_json, 1_700_000_000, now, false),
        Err(PrefetchError::SecurityRejected(_))
    ));
    let ok = parse_ytdlp_manifest_bytes(&http_json, 1_700_000_000, now, true)
        .expect("test hook allows http://");
    assert_eq!(ok.manifest.video.url, "http://127.0.0.1:8080/v.mp4");

    let file_json = sample_ytdlp_json("file:///etc/passwd", None);
    assert!(matches!(
        parse_ytdlp_manifest_bytes(&file_json, 1_700_000_000, now, true),
        Err(PrefetchError::SecurityRejected(_))
    ));

    // ytb-player 側の検証契約に合わせ、大文字スキームも送信前に拒否する
    let upper_json = sample_ytdlp_json("HTTPS://rr1---sn-test.googlevideo.com/v.mp4", None);
    assert!(matches!(
        parse_ytdlp_manifest_bytes(&upper_json, 1_700_000_000, now, false),
        Err(PrefetchError::SecurityRejected(_))
    ));
}

#[test]
fn security_rejects_control_chars_in_header_names_and_values() {
    let now = Instant::now();
    for (bad_key, bad_val) in [
        ("X-Bad\r\nInjected", "ok"),
        ("X-Good", "val\r\nEvil: 1"),
        ("X-Null\0", "ok"),
        ("X-Good", "val\0null"),
        ("X-Colon:Bad", "ok"),
        ("X-Space Bad", "ok"),
    ] {
        let payload = serde_json::to_vec(&json!({
            "title": "Bad Header",
            "requested_formats": [{
                "url": "https://rr1---sn-test.googlevideo.com/videoplayback?expire=1700001000",
                "vcodec": "avc1",
                "acodec": "mp4a",
                "http_headers": { bad_key: bad_val }
            }]
        }))
        .unwrap();
        assert!(
            matches!(
                parse_ytdlp_manifest_bytes(&payload, 1_700_000_000, now, false),
                Err(PrefetchError::SecurityRejected(_))
            ),
            "制御文字ヘッダ ({bad_key:?}: {bad_val:?}) を拒否すること"
        );
    }
}

#[test]
fn subtitles_filter_webvtt_exclude_tlang_prioritize_manual_ja_en_and_cap_128() {
    let mut manual = serde_json::Map::new();
    let mut auto = serde_json::Map::new();
    manual.insert(
        "fr".to_string(),
        json!([
            {"ext": "json3", "url": "https://www.youtube.com/api/timedtext?lang=fr&fmt=json3"},
            {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=fr&fmt=vtt"}
        ]),
    );
    manual.insert(
        "ja".to_string(),
        json!([
            {"ext": "srv3", "url": "https://www.youtube.com/api/timedtext?lang=ja&fmt=srv3"},
            {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=ja&fmt=vtt"}
        ]),
    );
    manual.insert(
        "en-US".to_string(),
        json!([{"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=en-US&fmt=vtt"}]),
    );
    // 自動翻訳（tlang=）は除外されること
    auto.insert(
        "ja".to_string(),
        json!([
            {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=en&tlang=ja&fmt=vtt"}
        ]),
    );
    auto.insert(
        "en".to_string(),
        json!([
            {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=en&fmt=vtt"}
        ]),
    );
    // 150 言語追加して 128 件切り詰めを確認
    for i in 0..150 {
        auto.insert(
            format!("zz-{i:03}"),
            json!([
                {"ext": "json3", "url": format!("https://www.youtube.com/api/timedtext?lang=zz-{i}&fmt=json3")},
                {"ext": "vtt", "url": format!("https://www.youtube.com/api/timedtext?lang=zz-{i}&fmt=vtt")}
            ]),
        );
    }

    let payload = serde_json::to_vec(&json!({
        "title": "Sub Test",
        "duration": 60.0,
        "requested_formats": [{
            "url": "https://rr1---sn-test.googlevideo.com/videoplayback?expire=1700001000",
            "vcodec": "avc1",
            "acodec": "mp4a"
        }],
        "subtitles": manual,
        "automatic_captions": auto
    }))
    .unwrap();

    let parsed =
        parse_ytdlp_manifest_bytes(&payload, 1_700_000_000, Instant::now(), false).expect("parsed");
    assert_eq!(
        parsed.manifest.subtitles.len(),
        MAX_IPC_MANIFEST_SUBTITLE_TRACKS
    );
    assert!(parsed
        .manifest
        .subtitles
        .iter()
        .all(|s| s.extension == "vtt"));
    assert!(parsed
        .manifest
        .subtitles
        .iter()
        .all(|s| !(s.automatic && s.url.contains("tlang="))));
    // 先頭順: 手動 ja -> 手動 en-US -> 手動 fr -> 自動 en -> 自動 zz-...
    assert_eq!(parsed.manifest.subtitles[0].language, "ja");
    assert!(!parsed.manifest.subtitles[0].automatic);
    assert_eq!(parsed.manifest.subtitles[1].language, "en-US");
    assert!(!parsed.manifest.subtitles[1].automatic);
    assert_eq!(parsed.manifest.subtitles[2].language, "fr");
    assert!(!parsed.manifest.subtitles[2].automatic);
    assert_eq!(parsed.manifest.subtitles[3].language, "en");
    assert!(parsed.manifest.subtitles[3].automatic);
}

#[test]
fn ipc_line_length_guard_shrinks_subtitles_and_falls_back_when_still_oversized() {
    let big_sub_url = format!("https://www.youtube.com/sub/{}", "a".repeat(3000));
    let subtitles: Vec<IpcManifestSubtitleSource> = (0..120)
        .map(|i| IpcManifestSubtitleSource {
            url: format!("{big_sub_url}/{i}.vtt"),
            language: format!("lang-{i:03}"),
            extension: "vtt".to_string(),
            automatic: false,
            headers: BTreeMap::new(),
        })
        .collect();
    let manifest = IpcManifestPayload {
        video: IpcManifestStreamSource {
            url: "https://rr1---sn-test.googlevideo.com/v".to_string(),
            headers: BTreeMap::new(),
            ext: "mp4".to_string(),
            protocol: "https".to_string(),
            codec: "av01".to_string(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(60.0),
        },
        audio: None,
        duration_seconds: Some(120.0),
        is_live: None,
        subtitles,
        title: "Oversized Subtitles".to_string(),
        source_url: None,
    };
    let cmd = build_load_manifest_command(
        &manifest,
        15.5,
        Some("https://www.youtube.com/watch?v=test"),
    )
    .expect("字幕段階縮小で 256 KiB 未満に収まること");
    assert_eq!(
        cmd[1]["source_url"],
        json!("https://www.youtube.com/watch?v=test")
    );
    let serialized = serde_json::to_string(&cmd).unwrap();
    assert!(serialized.len() + IPC_ENVELOPE_OVERHEAD_BYTES < MAX_IPC_LINE_BYTES);
    assert_eq!(cmd[3], json!({ "start": "15.5" }));
    let shrunk_subs = cmd[1]["subtitles"].as_array().unwrap().len();
    assert!(shrunk_subs <= 64);

    // 本体 URL 自体が 256 KiB を超える場合は安全に None（loadfile フォールバック）を返す
    let huge_manifest = IpcManifestPayload {
        video: IpcManifestStreamSource {
            url: format!(
                "https://rr1---sn-test.googlevideo.com/{}",
                "x".repeat(MAX_IPC_LINE_BYTES)
            ),
            headers: BTreeMap::new(),
            ext: String::new(),
            protocol: String::new(),
            codec: String::new(),
            width: None,
            height: None,
            fps: None,
        },
        audio: None,
        duration_seconds: None,
        is_live: None,
        subtitles: Vec::new(),
        title: String::new(),
        source_url: None,
    };
    assert!(build_load_manifest_command(&huge_manifest, 0.0, None).is_none());
}

#[test]
fn compute_prefetch_ttl_uses_min_expire_minus_300s_or_15min_fallback() {
    let now = 1_700_000_000;
    let ttl = compute_prefetch_ttl(
        "https://rr1---sn-a.googlevideo.com/v?expire=1700001800",
        Some("https://rr2---sn-b.googlevideo.com/a?expire=1700001000"),
        now,
    );
    assert_eq!(ttl, Duration::from_secs(700)); // min(1800, 1000) - 300 = 700

    // expire 300 秒以内は即時期限切れ（TTL=0）
    let expired = compute_prefetch_ttl(
        "https://rr1---sn-a.googlevideo.com/v?expire=1700000200",
        None,
        now,
    );
    assert_eq!(expired, Duration::ZERO);

    // expire 非含有時は 15 分固定 TTL
    let fallback = compute_prefetch_ttl("https://rr1---sn-a.googlevideo.com/v?itag=137", None, now);
    assert_eq!(fallback, Duration::from_secs(15 * 60));
}

#[test]
fn build_prefetch_ytdlp_args_includes_format_timeout_and_po_token() {
    let key = PrefetchKey {
        video_id: "YE7VzlLtp-4".to_string(),
        ytdl_format: "bv*[height<=1080]+ba/b".to_string(),
        po_token: Some("web.gvs+TOKEN123".to_string()),
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    let args = build_prefetch_ytdlp_args(&key, 12_500);
    assert!(args
        .windows(2)
        .any(|w| w == ["-f", "bv*[height<=1080]+ba/b"]));
    assert!(args.windows(2).any(|w| w == ["--socket-timeout", "13"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["--extractor-args", "youtube:po_token=web.gvs+TOKEN123"]));
    assert!(!args.iter().any(|a| a == "--js-runtimes"));
    assert_eq!(
        args.last().map(String::as_str),
        Some("https://www.youtube.com/watch?v=YE7VzlLtp-4")
    );
}

#[test]
fn build_prefetch_ytdlp_args_includes_js_runtime_deno_when_absolute() {
    let deno_path = if cfg!(windows) {
        PathBuf::from(r"C:\Users\dev\AppData\Local\yt-browser\bin\deno.exe")
    } else {
        PathBuf::from("/opt/yt-browser/bin/deno")
    };
    let expected = format!("deno:{}", deno_path.display());
    let key = PrefetchKey {
        video_id: "YE7VzlLtp-4".to_string(),
        ytdl_format: "bv*[height<=1080]+ba/b".to_string(),
        po_token: None,
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: Some(deno_path),
    };
    let args = build_prefetch_ytdlp_args(&key, 0);
    assert!(
        args.windows(2)
            .any(|w| w == ["--js-runtimes", expected.as_str()]),
        "args={args:?}"
    );
    // `--` より前に配置されること
    let js_idx = args.iter().position(|a| a == "--js-runtimes").unwrap();
    let sep_idx = args.iter().position(|a| a == "--").unwrap();
    assert!(js_idx < sep_idx);
}

fn make_test_manifest(video_url: &str, expires_at: Instant) -> PrefetchedManifest {
    PrefetchedManifest {
        manifest: IpcManifestPayload {
            video: IpcManifestStreamSource {
                url: video_url.to_string(),
                headers: BTreeMap::new(),
                ext: "mp4".to_string(),
                protocol: "https".to_string(),
                codec: "av01".to_string(),
                width: Some(1920),
                height: Some(1080),
                fps: Some(60.0),
            },
            audio: None,
            duration_seconds: Some(120.0),
            is_live: Some(false),
            subtitles: Vec::new(),
            title: "Test".to_string(),
            source_url: None,
        },
        expires_at,
        vod_cacheable: true,
        evicted: Arc::default(),
    }
}

#[tokio::test]
async fn prefetch_controller_lifecycle_mpv_isolation_pause_expiry_and_settings_invalidation() {
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    let db = Db::connect_in_memory().unwrap();
    let ytdlp = YtDlpResolver::new(None);
    let calls = Arc::new(AtomicUsize::new(0));
    let aborted = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let block_next = Arc::new(std::sync::atomic::AtomicBool::new(false));

    struct DropCounter(Arc<AtomicUsize>, bool);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            if !self.1 {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    let hook: PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        let aborted = Arc::clone(&aborted);
        let gate = Arc::clone(&gate);
        let block_next = Arc::clone(&block_next);
        Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            let aborted = Arc::clone(&aborted);
            let gate = Arc::clone(&gate);
            let should_block = block_next.load(Ordering::SeqCst);
            Box::pin(async move {
                let mut guard = DropCounter(aborted, false);
                if should_block {
                    gate.notified().await;
                }
                guard.1 = true;
                Ok(make_test_manifest(
                    &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                    Instant::now() + Duration::from_secs(600),
                ))
            })
        })
    };

    // 1. mpv バックエンドでは一切先読みを起動しない（M5 維持）
    let mpv_ctrl = PrefetchController::new(
        PlayerBackend::Mpv,
        Some(PrefetchContext {
            db: db.clone(),
            ytdlp_resolver: ytdlp.clone(),
        }),
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(Arc::clone(&hook)),
        Arc::new(ManifestCache::default()),
    );
    assert!(mpv_ctrl.subscribe_status().is_none());
    mpv_ctrl.sync_queue_head(true, Some("VID_B"), None);
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. ytb-player バックエンド: file-loaded 前（eligible=false）は起動しない
    let ctrl = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        Some(PrefetchContext {
            db: db.clone(),
            ytdlp_resolver: ytdlp.clone(),
        }),
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(Arc::clone(&hook)),
        Arc::new(ManifestCache::default()),
    );
    let mut status_rx = ctrl.subscribe_status().expect("ytb-player exposes status");
    ctrl.sync_queue_head(false, Some("VID_B"), None);
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 3. 再生中（ライブ duration==0.0 含む eligible=true）で起動して Ready へ到達
    ctrl.sync_queue_head(true, Some("VID_B"), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while *status_rx.borrow() != PrefetchStatus::Ready("VID_B".to_string()) {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("Ready 到達");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 4. 先頭不変の再武装ではキャッシュを温存し再起動しない
    ctrl.sync_queue_head(true, Some("VID_B"), None);
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 5. Ready 状態での一時停止は Ready を温存する
    ctrl.cancel_in_flight_on_pause();
    assert_eq!(
        *status_rx.borrow(),
        PrefetchStatus::Ready("VID_B".to_string())
    );

    // 6. 画質設定変更・PO Token 変更時は旧キャッシュを破棄して再先読みする
    db.setting_set(SETTING_QUALITY_FORMAT, "bv*[height<=720]+ba/b")
        .unwrap();
    ctrl.sync_queue_head(true, Some("VID_B"), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        while *status_rx.borrow() != PrefetchStatus::Ready("VID_B".to_string()) {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("画質変更後の再先読み完了");

    db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+NEWTOKEN")
        .unwrap();
    ctrl.sync_queue_head(true, Some("VID_B"), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
        while *status_rx.borrow() != PrefetchStatus::Ready("VID_B".to_string()) {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("PO Token 変更後の再先読み完了");

    // 7. InFlight 中に一時停止・先頭変更・キュークリアが来たら即座に abort される
    block_next.store(true, Ordering::SeqCst);
    ctrl.sync_queue_head(true, Some("VID_C"), None);
    assert_eq!(
        *status_rx.borrow(),
        PrefetchStatus::InFlight("VID_C".to_string())
    );
    tokio::task::yield_now().await;
    ctrl.cancel_in_flight_on_pause();
    tokio::time::timeout(Duration::from_secs(2), async {
        while aborted.load(Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pause による InFlight 即時キャンセル");
    assert_eq!(*status_rx.borrow(), PrefetchStatus::Idle);

    // キュークリア（head = None）でも InFlight を即時キャンセル
    ctrl.sync_queue_head(true, Some("VID_D"), None);
    tokio::task::yield_now().await;
    ctrl.sync_queue_head(true, None, None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while aborted.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("キュークリアによる InFlight 即時キャンセル");

    // 8. 期限切れ Ready は消費時に None（loadfile フォールバック）を返す
    let expired_key = PrefetchKey {
        video_id: "VID_EXP".to_string(),
        ytdl_format: "bv*[height<=720]+ba/b".to_string(),
        po_token: Some("web.gvs+NEWTOKEN".to_string()),
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    *ctrl.slot.lock().unwrap() = PrefetchSlot::Ready {
        key: expired_key.clone(),
        entry: Arc::new(make_test_manifest(
            "https://rr1---sn-test.googlevideo.com/expired",
            Instant::now() - Duration::from_secs(1),
        )),
    };
    assert!(ctrl.take_or_await_for_load(&expired_key).await.is_none());
}

#[tokio::test]
async fn prefetch_controller_coalesces_inflight_on_switch_without_double_spawn() {
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let hook: PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        let release = Arc::clone(&release);
        Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            Box::pin(async move {
                release.notified().await;
                Ok(make_test_manifest(
                    &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                    Instant::now() + Duration::from_secs(600),
                ))
            })
        })
    };

    let ctrl = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(hook),
        Arc::new(ManifestCache::default()),
    );
    ctrl.sync_queue_head(true, Some("VID_COALESCE"), None);
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let key = PrefetchKey {
        video_id: "VID_COALESCE".to_string(),
        ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
        po_token: None,
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    let waiter = {
        let ctrl = Arc::clone(&ctrl);
        let key = key.clone();
        tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
    };
    tokio::task::yield_now().await;
    release.notify_one();

    let entry = waiter
        .await
        .unwrap()
        .expect("InFlight 完了に合流してマニフェストを受け取れること");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let cmd = build_load_manifest_command(&entry.manifest, 42.5, None).expect("cmd built");
    assert_eq!(cmd[0], json!("load-manifest"));
    assert_eq!(cmd[2], json!("replace"));
    assert_eq!(cmd[3], json!({ "start": "42.5" }));
}

#[test]
fn muxed_single_url_without_codec_fields_populates_both_video_and_audio() {
    let now = Instant::now();
    let muxed_unspecified = serde_json::to_vec(&json!({
        "title": "Muxed Unspecified",
        "duration": 90.0,
        "url": "https://rr1---sn-test.googlevideo.com/muxed.mp4?expire=1700001000"
    }))
    .unwrap();
    let parsed = parse_ytdlp_manifest_bytes(&muxed_unspecified, 1_700_000_000, now, false).unwrap();
    assert_eq!(
        parsed.manifest.audio.as_ref().map(|a| a.url.as_str()),
        Some(parsed.manifest.video.url.as_str()),
        "vcodec/acodec 省略の単一 URL は same_media_input 経路で音声も開けるよう audio にも設定すること"
    );

    let video_only = serde_json::to_vec(&json!({
        "title": "Video Only",
        "duration": 90.0,
        "url": "https://rr1---sn-test.googlevideo.com/vonly.mp4?expire=1700001000",
        "vcodec": "av01",
        "acodec": "none"
    }))
    .unwrap();
    let parsed_vonly = parse_ytdlp_manifest_bytes(&video_only, 1_700_000_000, now, false).unwrap();
    assert!(parsed_vonly.manifest.audio.is_none());
}

#[tokio::test]
async fn coalescing_inflight_survives_pause_and_queue_update_until_resolved() {
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let hook: PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        let release = Arc::clone(&release);
        Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            Box::pin(async move {
                release.notified().await;
                Ok(make_test_manifest(
                    &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                    Instant::now() + Duration::from_secs(600),
                ))
            })
        })
    };

    let ctrl = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(hook),
        Arc::new(ManifestCache::default()),
    );
    ctrl.sync_queue_head(true, Some("VID_COAL"), None);
    tokio::task::yield_now().await;

    let key = PrefetchKey {
        video_id: "VID_COAL".to_string(),
        ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
        po_token: None,
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    let waiter = {
        let ctrl = Arc::clone(&ctrl);
        let key = key.clone();
        tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
    };
    tokio::task::yield_now().await;

    // 合流待機中に pause や eligible=false のキュー更新・キュークリアが割り込んでも潰されないこと
    ctrl.cancel_in_flight_on_pause();
    ctrl.sync_queue_head(false, Some("VID_COAL"), None);
    ctrl.sync_queue_head(false, None, None);

    release.notify_one();
    let entry = waiter
        .await
        .unwrap()
        .expect("合流待機中の InFlight は一時停止・キュー更新で中断されず完了すること");
    assert_eq!(
        entry.manifest.video.url,
        "https://rr1---sn-test.googlevideo.com/VID_COAL"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn subtitles_inherit_top_level_headers_and_reject_non_tchar_header_names() {
    let now = Instant::now();
    let bytes = serde_json::to_vec(&json!({
        "title": "Sub Headers",
        "duration": 60.0,
        "http_headers": {
            "User-Agent": "Mozilla/5.0 Test",
            "Accept-Language": "ja,en;q=0.9"
        },
        "url": "https://rr1---sn-test.googlevideo.com/v.mp4?expire=1700001000",
        "vcodec": "av01",
        "acodec": "opus",
        "subtitles": {
            "ja": [{
                "ext": "vtt",
                "url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja"
            }],
            "en": [{
                "ext": "vtt",
                "url": "https://www.youtube.com/api/timedtext?v=abc&lang=en",
                "http_headers": {
                    "Accept-Language": "en-US"
                }
            }],
            "fr": [{
                "ext": "vtt",
                "url": "https://www.youtube.com/api/timedtext?v=abc&lang=fr",
                "http_headers": {
                    "Bad(Header)": "x"
                }
            }]
        }
    }))
    .unwrap();
    let parsed = parse_ytdlp_manifest_bytes(&bytes, 1_700_000_000, now, false).unwrap();
    // `fr` は非 tchar ヘッダ名 `Bad(Header)` を含むため除外されること
    assert_eq!(parsed.manifest.subtitles.len(), 2);
    let ja = &parsed.manifest.subtitles[0];
    assert_eq!(ja.language, "ja");
    assert_eq!(
        ja.headers.get("User-Agent").map(String::as_str),
        Some("Mozilla/5.0 Test")
    );
    assert_eq!(
        ja.headers.get("Accept-Language").map(String::as_str),
        Some("ja,en;q=0.9")
    );
    let en = &parsed.manifest.subtitles[1];
    assert_eq!(en.language, "en");
    assert_eq!(
        en.headers.get("User-Agent").map(String::as_str),
        Some("Mozilla/5.0 Test")
    );
    assert_eq!(
        en.headers.get("Accept-Language").map(String::as_str),
        Some("en-US")
    );

    // ストリーム本体側も非 tchar ヘッダ名（`/` や `(` 等）を拒否すること
    let bad_stream = serde_json::to_vec(&json!({
        "title": "Bad Header",
        "url": "https://rr1---sn-test.googlevideo.com/v.mp4",
        "http_headers": { "X/Bad": "1" }
    }))
    .unwrap();
    assert!(matches!(
        parse_ytdlp_manifest_bytes(&bad_stream, 1_700_000_000, now, false),
        Err(PrefetchError::SecurityRejected(_))
    ));
}

#[test]
fn pc_01_parse_ytdlp_manifest_bytes_marks_vod_cacheable_strictly() {
    let now = Instant::now();
    let make_payload = |extra: Value| -> Vec<u8> {
        let mut obj = json!({
            "title": "Test Video",
            "duration": 120.0,
            "url": "https://rr1---sn-test.googlevideo.com/v.mp4",
            "protocol": "https",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "is_live": false,
            "live_status": "not_live"
        });
        for (k, v) in extra.as_object().unwrap() {
            obj.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        serde_json::to_vec(&obj).unwrap()
    };

    // 許可: not_live / was_live / live_status 欠落（かつ is_live == Some(false)）
    for extra in [
        json!({ "live_status": "not_live" }),
        json!({ "live_status": "was_live" }),
        json!({ "live_status": null }),
    ] {
        let parsed = parse_ytdlp_manifest_bytes(&make_payload(extra), 1_700_000_000, now, false)
            .expect("valid vod");
        assert!(parsed.vod_cacheable);
        assert_eq!(parsed.manifest.is_live, Some(false));
    }

    // 罠 1: is_upcoming は現行実装で manifest.is_live = Some(false) へ畳まれるが
    // vod_cacheable は必ず false になること
    let upcoming = parse_ytdlp_manifest_bytes(
        &make_payload(json!({ "is_live": false, "live_status": "is_upcoming" })),
        1_700_000_000,
        now,
        false,
    )
    .expect("upcoming parses");
    assert_eq!(upcoming.manifest.is_live, Some(false));
    assert!(!upcoming.vod_cacheable);

    // その他非キャッシュ対象: is_live / post_live / is_live=null / duration=0 / HLS 3 条件
    for extra in [
        json!({ "is_live": true, "live_status": "is_live" }),
        json!({ "is_live": false, "live_status": "post_live" }),
        json!({ "is_live": null, "live_status": "not_live" }),
        json!({ "duration": 0.0 }),
        json!({ "duration": null }),
        json!({ "protocol": "m3u8_native" }),
        json!({ "protocol": "hls" }),
        json!({ "protocol": "", "ext": "m3u8" }),
        json!({ "protocol": "", "ext": "", "url": "https://rr1---sn-test.googlevideo.com/master.m3u8?foo=1" }),
    ] {
        let parsed = parse_ytdlp_manifest_bytes(&make_payload(extra), 1_700_000_000, now, false)
            .expect("parses");
        assert!(!parsed.vod_cacheable, "should reject non-VOD manifest");
    }
    // 分離音声側が protocol 欠落 + .m3u8 URL でも非キャッシュになること
    let audio_hls = serde_json::to_vec(&json!({
        "title": "Audio HLS",
        "duration": 120.0,
        "is_live": false,
        "live_status": "not_live",
        "requested_formats": [
            {
                "url": "https://rr1---sn-test.googlevideo.com/v.mp4",
                "vcodec": "avc1",
                "acodec": "none",
                "ext": "mp4",
                "protocol": "https"
            },
            {
                "url": "https://rr1---sn-test.googlevideo.com/a.m3u8#frag",
                "vcodec": "none",
                "acodec": "mp4a",
                "ext": "",
                "protocol": ""
            }
        ]
    }))
    .unwrap();
    let parsed_audio_hls =
        parse_ytdlp_manifest_bytes(&audio_hls, 1_700_000_000, now, false).expect("parses");
    assert!(!parsed_audio_hls.vod_cacheable);
}

#[tokio::test]
async fn pc_02_shared_cache_promotes_ready_without_respawning_resolver_and_separates_keys() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};

    let cache = Arc::new(ManifestCache::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        Arc::new(move |key, _timeout_ms| {
            let calls = Arc::clone(&calls);
            Box::pin(async move {
                calls.fetch_add(1, AtomOrd::SeqCst);
                let mut entry = make_test_manifest(
                    &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                    Instant::now() + Duration::from_secs(600),
                );
                if key.video_id == "VID_LIVE" {
                    entry.vod_cacheable = false;
                    entry.manifest.is_live = Some(true);
                }
                Ok(entry)
            })
        })
    };

    let producer = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(Arc::clone(&hook)),
        Arc::clone(&cache),
    );
    let mut prod_rx = producer.subscribe_status().unwrap();
    producer.sync_queue_head(true, Some("VID_VOD"), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while *prod_rx.borrow() != PrefetchStatus::Ready("VID_VOD".to_string()) {
            prod_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(AtomOrd::SeqCst), 1);

    // 別コントローラ（共有キャッシュ）は yt-dlp 再起動なしで Ready へ昇格する
    let consumer = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(Arc::clone(&hook)),
        Arc::clone(&cache),
    );
    let cons_rx = consumer.subscribe_status().unwrap();
    consumer.sync_queue_head(true, Some("VID_VOD"), None);
    assert_eq!(
        *cons_rx.borrow(),
        PrefetchStatus::Ready("VID_VOD".to_string())
    );
    assert_eq!(calls.load(AtomOrd::SeqCst), 1);

    // 空スロットまたは別キー破棄後の take_or_await_for_load も共有キャッシュからヒットする
    let consumer_empty = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(Arc::clone(&hook)),
        Arc::clone(&cache),
    );
    let base_key = PrefetchKey {
        video_id: "VID_VOD".to_string(),
        ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
        po_token: None,
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    assert!(consumer_empty
        .take_or_await_for_load(&base_key)
        .await
        .is_some());

    // 画質変更キーは分離されてキャッシュミスし、resolver が起動される
    let mut alt_fmt_key = base_key.clone();
    alt_fmt_key.ytdl_format = "bv*[height<=720]+ba/b".to_string();
    assert!(consumer_empty
        .take_or_await_for_load(&alt_fmt_key)
        .await
        .is_none());

    // 非 VOD (vod_cacheable == false) は共有キャッシュへ格納されない
    producer.sync_queue_head(true, Some("VID_LIVE"), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while *prod_rx.borrow() != PrefetchStatus::Ready("VID_LIVE".to_string()) {
            prod_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(AtomOrd::SeqCst), 2);
    // 別コントローラで Ready 昇格済みのエントリも、他インスタンスからの evict_cached_video で失効する
    let ready_peer = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(Arc::clone(&hook)),
        Arc::clone(&cache),
    );
    let peer_rx = ready_peer.subscribe_status().unwrap();
    ready_peer.sync_queue_head(true, Some("VID_VOD"), None);
    assert_eq!(
        *peer_rx.borrow(),
        PrefetchStatus::Ready("VID_VOD".to_string())
    );
    assert_eq!(calls.load(AtomOrd::SeqCst), 2);
    producer.evict_cached_video("VID_VOD");
    assert!(ready_peer.take_or_await_for_load(&base_key).await.is_none());
    // Evict 後は同キーの sync_queue_head で再解決が走る（失効済み Ready を温存しない）
    ready_peer.sync_queue_head(true, Some("VID_VOD"), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(AtomOrd::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn pc_03_stale_inflight_completion_does_not_populate_shared_cache() {
    let cache = Arc::new(ManifestCache::default());
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let hook: PrefetchResolverHook = {
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        Arc::new(move |key, _timeout_ms| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Box::pin(async move {
                started.notify_waiters();
                release.notified().await;
                Ok(make_test_manifest(
                    &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                    Instant::now() + Duration::from_secs(600),
                ))
            })
        })
    };

    let ctrl = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(hook),
        Arc::clone(&cache),
    );
    ctrl.sync_queue_head(true, Some("VID_STALE"), None);
    started.notified().await;
    ctrl.cancel_all();
    release.notify_waiters();
    tokio::task::yield_now().await;
    assert_eq!(cache.len(), 0);
}

#[tokio::test]
async fn pc_04_deno_path_and_managed_install_separate_prefetch_key_and_invalidate_cache() {
    let dir = tempfile::tempdir().unwrap();
    let managed_bin = dir.path().join("managed_bin");
    std::fs::create_dir_all(&managed_bin).unwrap();
    let deno_setting_a = dir
        .path()
        .join(crate::yt::executable_file_name("deno_setting_a"));
    let deno_setting_b = dir
        .path()
        .join(crate::yt::executable_file_name("deno_setting_b"));
    let managed_deno = managed_bin.join(crate::yt::executable_file_name("deno"));

    let db = Db::connect_in_memory().unwrap();
    let resolver = YtDlpResolver::new(None).with_managed_bin_dir(Some(managed_bin));
    let seen: Arc<Mutex<Vec<PrefetchKey>>> = Arc::new(Mutex::new(Vec::new()));
    let hook: PrefetchResolverHook = {
        let seen = Arc::clone(&seen);
        Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                let vid = key.video_id.clone();
                seen.lock().unwrap().push(key);
                Ok(make_test_manifest(
                    &format!("https://rr1---sn-test.googlevideo.com/{vid}"),
                    Instant::now() + Duration::from_secs(600),
                ))
            })
        })
    };
    let cache = Arc::new(ManifestCache::default());
    let ctrl = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        Some(PrefetchContext {
            db: db.clone(),
            ytdlp_resolver: resolver,
        }),
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        Some(hook),
        Arc::clone(&cache),
    );

    let status_rx = ctrl.subscribe_status().unwrap();
    async fn wait_ready_with_seen_len(
        seen: &Arc<Mutex<Vec<PrefetchKey>>>,
        status_rx: &watch::Receiver<PrefetchStatus>,
        expected: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let done = seen.lock().unwrap().len() >= expected
                    && *status_rx.borrow() == PrefetchStatus::Ready("VID_DENO".to_string());
                if done {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    // 1. 初期状態（deno.path 未設定・管理下 deno なし）は js_runtime_deno=None で解決される
    ctrl.sync_queue_head(true, Some("VID_DENO"), None);
    wait_ready_with_seen_len(&seen, &status_rx, 1).await;
    assert_eq!(seen.lock().unwrap()[0].js_runtime_deno, None);

    // 2. deno.path 設定後は旧キャッシュと分離され、新しい js_runtime_deno で再解決される
    db.setting_set(
        crate::yt::SETTING_DENO_PATH,
        &deno_setting_a.display().to_string(),
    )
    .unwrap();
    ctrl.sync_queue_head(true, Some("VID_DENO"), None);
    wait_ready_with_seen_len(&seen, &status_rx, 2).await;
    let key_a = seen.lock().unwrap()[1].clone();
    assert_eq!(key_a.js_runtime_deno, Some(deno_setting_a.clone()));

    // 3. deno.path を別パスへ変更すると再びキャッシュ分離され再解決される
    db.setting_set(
        crate::yt::SETTING_DENO_PATH,
        &deno_setting_b.display().to_string(),
    )
    .unwrap();
    ctrl.sync_queue_head(true, Some("VID_DENO"), None);
    wait_ready_with_seen_len(&seen, &status_rx, 3).await;
    assert_eq!(
        seen.lock().unwrap()[2].js_runtime_deno,
        Some(deno_setting_b.clone())
    );

    // 4. deno.path クリア後に管理下 deno を配置して再評価すると管理下 deno パスで解決される
    db.setting_set(crate::yt::SETTING_DENO_PATH, "").unwrap();
    std::fs::write(&managed_deno, b"stub").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&managed_deno, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    ctrl.sync_queue_head(true, Some("VID_DENO"), None);
    wait_ready_with_seen_len(&seen, &status_rx, 4).await;
    assert_eq!(
        seen.lock().unwrap()[3].js_runtime_deno,
        Some(managed_deno.clone())
    );

    // 5. 共有キャッシュ上のキー分離: 旧 deno_setting_a と未解決パスは別エントリとして扱われる
    let mut key_missing = key_a.clone();
    key_missing.js_runtime_deno = Some(dir.path().join("other_deno.exe"));
    assert!(ctrl.get_cached_manifest(&key_a).is_some());
    assert!(ctrl.get_cached_manifest(&key_missing).is_none());
}

#[test]
fn build_load_manifest_command_raw_matches_legacy_json() {
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), "Mozilla/5.0".to_string());
    let manifest = IpcManifestPayload {
        video: IpcManifestStreamSource {
            url: "https://rr1---sn-a.googlevideo.com/v".to_string(),
            headers: headers.clone(),
            ext: "mp4".to_string(),
            protocol: "https".to_string(),
            codec: "av01".to_string(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(60.0),
        },
        audio: Some(IpcManifestStreamSource {
            url: "https://rr2---sn-b.googlevideo.com/a".to_string(),
            headers,
            ext: "webm".to_string(),
            protocol: "https".to_string(),
            codec: "opus".to_string(),
            width: None,
            height: None,
            fps: None,
        }),
        duration_seconds: Some(123.5),
        is_live: Some(false),
        subtitles: vec![IpcManifestSubtitleSource {
            url: "https://example.com/sub.vtt".to_string(),
            language: "ja".to_string(),
            extension: "vtt".to_string(),
            automatic: false,
            headers: BTreeMap::new(),
        }],
        title: "タイトル\"改行\nテスト".to_string(),
        source_url: None,
    };
    let fallback_url = "https://www.youtube.com/watch?v=rawtest";
    let raw = build_load_manifest_command_raw(&manifest, 15.5, Some(fallback_url)).unwrap();
    let mut expected_payload = manifest.clone();
    expected_payload.source_url = Some(fallback_url.to_string());
    let expected_value = Value::Array(vec![
        json!("load-manifest"),
        serde_json::to_value(&expected_payload).unwrap(),
        json!("replace"),
        json!({ "start": "15.5" }),
    ]);
    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), expected_value);
    // serde_json::to_value 経由の BTreeMap キー整列を挟まない点を含め、直接直列化と完全一致すること
    let expected_direct = format!(
        r#"["load-manifest",{},"replace",{{"start":"15.5"}}]"#,
        serde_json::to_string(&expected_payload).unwrap()
    );
    assert_eq!(raw, expected_direct);
}

#[tokio::test]
async fn prewarm_manifest_dns_resolves_two_hosts_concurrently() {
    let make_manifest = |video_url: &str, audio_url: &str| IpcManifestPayload {
        video: IpcManifestStreamSource {
            url: video_url.to_string(),
            headers: BTreeMap::new(),
            ext: String::new(),
            protocol: String::new(),
            codec: String::new(),
            width: None,
            height: None,
            fps: None,
        },
        audio: Some(IpcManifestStreamSource {
            url: audio_url.to_string(),
            headers: BTreeMap::new(),
            ext: String::new(),
            protocol: String::new(),
            codec: String::new(),
            width: None,
            height: None,
            fps: None,
        }),
        duration_seconds: Some(60.0),
        is_live: Some(false),
        subtitles: Vec::new(),
        title: "DNS Parallel".to_string(),
        source_url: None,
    };

    let same_host = make_manifest(
        "https://rr1---sn-a.googlevideo.com/v",
        "https://RR1---SN-A.GOOGLEVIDEO.COM/a",
    );
    assert_eq!(
        collect_manifest_dns_hosts(&same_host),
        [Some("rr1---sn-a.googlevideo.com".to_string()), None]
    );

    let two_hosts = make_manifest(
        "https://rr1---sn-a.googlevideo.com/v",
        "https://rr2---sn-b.googlevideo.com/a",
    );
    let hosts = collect_manifest_dns_hosts(&two_hosts);
    assert_eq!(
        hosts,
        [
            Some("rr1---sn-a.googlevideo.com".to_string()),
            Some("rr2---sn-b.googlevideo.com".to_string()),
        ]
    );

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let arrived = tokio::time::timeout(
        Duration::from_secs(1),
        prewarm_hosts_with(hosts, |host| {
            let barrier = Arc::clone(&barrier);
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().unwrap().push(host);
                barrier.wait().await;
            }
        }),
    )
    .await;
    assert!(arrived.is_ok(), "2 ホストの DNS 解決が並列実行されること");
    let mut resolved = seen.lock().unwrap().clone();
    resolved.sort();
    assert_eq!(
        resolved,
        vec![
            "rr1---sn-a.googlevideo.com".to_string(),
            "rr2---sn-b.googlevideo.com".to_string(),
        ]
    );
}

/// CR-02: 極端に大きい `expire` でも TTL を `MANIFEST_CACHE_MAX_TTL`（45 分）でクランプし、
/// `parse_ytdlp_manifest_bytes` でパニックせず上限 TTL のマニフェストを返す。
#[test]
fn cr02_compute_prefetch_ttl_clamps_extreme_expire() {
    let now_unix = 1_700_000_000;
    let max_ttl = MANIFEST_CACHE_MAX_TTL;
    let video_max = format!("https://rr1---sn-a.googlevideo.com/v?expire={}", u64::MAX);
    assert_eq!(compute_prefetch_ttl(&video_max, None, now_unix), max_ttl);

    let video_day = format!(
        "https://rr1---sn-a.googlevideo.com/v?expire={}",
        now_unix + 86_400
    );
    assert_eq!(compute_prefetch_ttl(&video_day, None, now_unix), max_ttl);

    // 片方が極端値でももう片方が短ければ短い方を採用する
    assert_eq!(
        compute_prefetch_ttl(
            &video_max,
            Some("https://rr2---sn-b.googlevideo.com/a?expire=1700001000"),
            now_unix,
        ),
        Duration::from_secs(700)
    );

    let now_instant = Instant::now();
    let bytes = sample_ytdlp_json(&video_max, None);
    let parsed = parse_ytdlp_manifest_bytes(&bytes, now_unix, now_instant, false)
        .expect("極端 expire でもオーバーフローせずクランプされること");
    assert_eq!(parsed.expires_at, now_instant + max_ttl);
}

/// CR-02: `take_or_await_for_load` の待機中に送信側が未送出のままドロップされても、
/// 同一キーの場合のみスロットを `Empty` / `Idle` へ戻し、別キーへ置換済みのスロットは保護する。
#[tokio::test]
async fn cr02_take_or_await_for_load_clears_same_key_on_sender_drop() {
    let ctrl = PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        DEFAULT_YTDL_FORMAT.to_string(),
        None,
        30_000,
        Some("yt-dlp".to_string()),
        None,
        None,
        Arc::new(ManifestCache::default()),
    );
    let mut status_rx = ctrl.subscribe_status().unwrap();
    let key = PrefetchKey {
        video_id: "VID_CR02_SAME".to_string(),
        ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
        po_token: None,
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };

    let (tx, rx) = watch::channel::<PrefetchWatchValue>(None);
    {
        let mut slot = ctrl.slot.lock().unwrap();
        *slot = PrefetchSlot::InFlight {
            key: key.clone(),
            abort_guard: PrefetchAbortGuard(None),
            rx,
            coalescing: false,
        };
        let _ = ctrl
            .status_tx
            .send(PrefetchStatus::InFlight(key.video_id.clone()));
    }

    let waiter = {
        let ctrl = Arc::clone(&ctrl);
        let key = key.clone();
        tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
    };
    for _ in 0..64 {
        let is_coalescing = matches!(
            &*ctrl.slot.lock().unwrap(),
            PrefetchSlot::InFlight {
                coalescing: true,
                ..
            }
        );
        if is_coalescing {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(matches!(
        &*ctrl.slot.lock().unwrap(),
        PrefetchSlot::InFlight {
            coalescing: true,
            ..
        }
    ));

    let gen_before = ctrl.gen.load(Ordering::SeqCst);
    drop(tx);
    assert!(waiter.await.unwrap().is_none());
    assert!(matches!(*ctrl.slot.lock().unwrap(), PrefetchSlot::Empty));
    assert!(ctrl.gen.load(Ordering::SeqCst) > gen_before);
    assert_eq!(*status_rx.borrow_and_update(), PrefetchStatus::Idle);

    // 別キーへ差し替わった後の旧送信側ドロップでは新キーのスロットを消さない
    let other_key = PrefetchKey {
        video_id: "VID_CR02_OTHER".to_string(),
        ..key.clone()
    };
    let (stale_tx, stale_rx) = watch::channel::<PrefetchWatchValue>(None);
    let (_other_tx, other_rx) = watch::channel::<PrefetchWatchValue>(None);
    {
        let mut slot = ctrl.slot.lock().unwrap();
        *slot = PrefetchSlot::InFlight {
            key: key.clone(),
            abort_guard: PrefetchAbortGuard(None),
            rx: stale_rx,
            coalescing: false,
        };
    }
    let stale_waiter = {
        let ctrl = Arc::clone(&ctrl);
        let key = key.clone();
        tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
    };
    for _ in 0..64 {
        let is_coalescing = matches!(
            &*ctrl.slot.lock().unwrap(),
            PrefetchSlot::InFlight {
                coalescing: true,
                ..
            }
        );
        if is_coalescing {
            break;
        }
        tokio::task::yield_now().await;
    }
    {
        let mut slot = ctrl.slot.lock().unwrap();
        *slot = PrefetchSlot::InFlight {
            key: other_key.clone(),
            abort_guard: PrefetchAbortGuard(None),
            rx: other_rx,
            coalescing: false,
        };
    }
    drop(stale_tx);
    assert!(stale_waiter.await.unwrap().is_none());
    assert!(matches!(
        &*ctrl.slot.lock().unwrap(),
        PrefetchSlot::InFlight { key, .. } if key == &other_key
    ));
}

#[test]
fn twitch_capabilities_control_url_po_token_and_live_prefetch() {
    let live_key = PrefetchKey {
        video_id: "tw:live:shroud".to_string(),
        ytdl_format: "best".to_string(),
        po_token: Some("web.gvs+SECRET".to_string()),
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    let live_args = build_prefetch_ytdlp_args(&live_key, 15_000);
    assert!(!live_args.iter().any(|a| a.contains("po_token")));
    assert_eq!(
        live_args.last().map(String::as_str),
        Some("https://www.twitch.tv/shroud")
    );

    let vod_key = PrefetchKey {
        video_id: "tw:vod:123456789".to_string(),
        ytdl_format: "best".to_string(),
        po_token: Some("web.gvs+SECRET".to_string()),
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    let vod_args = build_prefetch_ytdlp_args(&vod_key, 15_000);
    assert!(!vod_args.iter().any(|a| a.contains("po_token")));
    assert_eq!(
        vod_args.last().map(String::as_str),
        Some("https://www.twitch.tv/videos/123456789")
    );

    let clip_key = PrefetchKey {
        video_id: "tw:clip:FunSlug-1".to_string(),
        ytdl_format: "best".to_string(),
        po_token: Some("web.gvs+SECRET".to_string()),
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    };
    let clip_args = build_prefetch_ytdlp_args(&clip_key, 15_000);
    assert!(!clip_args.iter().any(|a| a.contains("po_token")));
    assert_eq!(
        clip_args.last().map(String::as_str),
        Some("https://clips.twitch.tv/FunSlug-1")
    );

    assert!(crate::mpv::should_skip_prefetch_for_video("tw:live:shroud"));
    assert!(!crate::mpv::should_skip_prefetch_for_video(
        "tw:vod:123456789"
    ));
    assert!(!crate::mpv::should_skip_prefetch_for_video(
        "tw:clip:FunSlug-1"
    ));
    assert!(!crate::mpv::should_skip_prefetch_for_video("dQw4w9WgXcQ"));
    assert!(!crate::mpv::supports_sponsorblock_for_video(
        "tw:vod:123456789"
    ));
    assert!(crate::mpv::supports_sponsorblock_for_video("dQw4w9WgXcQ"));
    assert_eq!(crate::mpv::watch_url_for_playback("tw:live:BAD"), "");
}

#[tokio::test]
async fn prefetch_controller_skips_twitch_live_head() {
    use std::sync::atomic::AtomicUsize;

    let called = Arc::new(AtomicUsize::new(0));
    let called_clone = Arc::clone(&called);
    let hook: PrefetchResolverHook = Arc::new(move |_key, _timeout| {
        called_clone.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(PrefetchError::Spawn("should not be called".to_string())) })
    });
    let ctrl = Arc::new(PrefetchController::new(
        PlayerBackend::YtbPlayer,
        None,
        "best".to_string(),
        Some("web.gvs+SECRET".to_string()),
        15_000,
        Some("yt-dlp".to_string()),
        None,
        Some(hook),
        Arc::new(ManifestCache::default()),
    ));
    ctrl.sync_queue_head(true, Some("tw:live:shroud"), None);
    tokio::task::yield_now().await;
    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert!(matches!(*ctrl.slot.lock().unwrap(), PrefetchSlot::Empty));
}

fn make_vod_entry(expires_in: Duration, vod_cacheable: bool) -> PrefetchedManifest {
    PrefetchedManifest {
        manifest: IpcManifestPayload {
            video: IpcManifestStreamSource {
                url: "https://rr1---sn-test.googlevideo.com/v?expire=9999999999".to_string(),
                headers: BTreeMap::new(),
                ext: "mp4".to_string(),
                protocol: "https".to_string(),
                codec: "avc1".to_string(),
                width: Some(1920),
                height: Some(1080),
                fps: Some(30.0),
            },
            audio: None,
            duration_seconds: Some(120.0),
            is_live: Some(false),
            subtitles: Vec::new(),
            title: "Hover VOD".to_string(),
            source_url: None,
        },
        expires_at: Instant::now() + expires_in,
        vod_cacheable,
        evicted: Arc::default(),
    }
}

#[test]
fn wave2a_parse_manifest_resolved_event_enforces_vod_ttl_and_security() {
    let now_unix = 1_700_000_000;
    let now = Instant::now();
    let valid_ev = json!({
        "source_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        "format_expression": "best",
        "manifest": {
            "video": {
                "url": format!("https://rr1---sn-test.googlevideo.com/v?expire={}", now_unix + 7200),
                "ext": "mp4",
                "protocol": "https",
                "codec": "avc1",
                "width": 1920,
                "height": 1080,
                "fps": 60.0
            },
            "duration_seconds": 180.0,
            "raw_is_live": false,
            "raw_live_status": "not_live",
            "subtitles": [],
            "title": "Sample VOD",
            "source_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        }
    });
    let (src_url, fmt, entry) =
        manifest::parse_manifest_resolved_event(&valid_ev, now_unix, now).expect("valid VOD");
    assert_eq!(src_url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert_eq!(fmt, "best");
    assert!(entry.vod_cacheable);
    assert_eq!(entry.expires_at, now + MANIFEST_CACHE_MAX_TTL);

    // 期限切れ expire URL は拒否
    let mut expired = valid_ev.clone();
    expired["manifest"]["video"]["url"] = json!(format!(
        "https://rr1---sn-test.googlevideo.com/v?expire={}",
        now_unix + 100
    ));
    assert!(manifest::parse_manifest_resolved_event(&expired, now_unix, now).is_err());

    // raw_is_live 欠落・true・is_upcoming・HLS・http://・不正ヘッダは拒否
    for mutate in [
        Box::new(|v: &mut Value| {
            v["manifest"].as_object_mut().unwrap().remove("raw_is_live");
        }) as Box<dyn Fn(&mut Value)>,
        Box::new(|v: &mut Value| v["manifest"]["raw_is_live"] = json!(true)),
        Box::new(|v: &mut Value| v["manifest"]["raw_live_status"] = json!("is_upcoming")),
        Box::new(|v: &mut Value| v["manifest"]["duration_seconds"] = json!(0.0)),
        Box::new(|v: &mut Value| v["manifest"]["video"]["protocol"] = json!("m3u8_native")),
        Box::new(|v: &mut Value| {
            v["manifest"]["video"]["url"] = json!("http://127.0.0.1/v.mp4?expire=9999999999");
        }),
        Box::new(|v: &mut Value| {
            v["manifest"]["video"]["headers"] = json!({ "X-Bad\r\nKey": "val" });
        }),
    ] {
        let mut bad = valid_ev.clone();
        mutate(&mut bad);
        assert!(
            manifest::parse_manifest_resolved_event(&bad, now_unix, now).is_err(),
            "不正ペイロードを拒否すること: {bad}"
        );
    }

    // 256 KiB 以上は拒否
    let mut oversized = valid_ev;
    oversized["manifest"]["video"]["url"] = json!(format!(
        "https://rr1---sn-test.googlevideo.com/{}",
        "x".repeat(MAX_IPC_LINE_BYTES)
    ));
    assert!(manifest::parse_manifest_resolved_event(&oversized, now_unix, now).is_err());
}

#[test]
fn wave2a_is_ytdlp_rate_limited_stderr_detection() {
    assert!(dns::is_ytdlp_rate_limited_stderr(
        b"ERROR: [youtube] dQw4w9WgXcQ: HTTP Error 429: Too Many Requests"
    ));
    assert!(dns::is_ytdlp_rate_limited_stderr(b"429: too many requests"));
    assert!(!dns::is_ytdlp_rate_limited_stderr(
        b"ERROR: HTTP Error 403: Forbidden"
    ));
    assert!(!dns::is_ytdlp_rate_limited_stderr(b"Video unavailable"));
}

#[tokio::test]
async fn wave2a_hover_prefetch_debounce_concurrency_cache_cooldown_and_guards() {
    use std::sync::atomic::AtomicUsize;

    let tmp = tempfile::tempdir().unwrap();
    let db = Db::connect(&tmp.path().join("hover.db")).unwrap();
    db.setting_set(crate::mpv::SETTING_PLAYER_BACKEND, "ytb-player")
        .unwrap();
    db.setting_set(SETTING_QUALITY_FORMAT, "best").unwrap();
    let resolver = YtDlpResolver::new(None);
    let cache = Arc::new(ManifestCache::default());
    let rt = tokio::runtime::Handle::current();

    // 1. デバウンス未満で離脱時は 0 回、連続切替時は最後 1 件のみ起動
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_cb = Arc::clone(&calls);
    let hook: PrefetchResolverHook = Arc::new(move |key, _| {
        calls_cb.lock().unwrap().push(key.video_id);
        Box::pin(async { Ok(make_vod_entry(Duration::from_secs(300), true)) })
    });
    let ctrl = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver.clone(),
        Arc::clone(&cache),
        hook,
        Duration::from_millis(60),
        Duration::from_millis(200),
        Duration::from_millis(200),
    );
    ctrl.on_hover_enter("vidHover001", &rt);
    tokio::time::sleep(Duration::from_millis(20)).await;
    ctrl.on_hover_leave("vidHover001");
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(calls.lock().unwrap().is_empty());

    // Twitch live / 不正 ID は無視
    ctrl.on_hover_enter("tw:live:shroud", &rt);
    ctrl.on_hover_enter("invalid id!", &rt);
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(calls.lock().unwrap().is_empty());

    // A -> B -> C の高速遷移は C のみ 1 回実行し ManifestCache へ格納
    ctrl.on_hover_enter("vidHover00A", &rt);
    ctrl.on_hover_enter("vidHover00B", &rt);
    ctrl.on_hover_enter("vidHover00C", &rt);
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(*calls.lock().unwrap(), vec!["vidHover00C".to_string()]);
    let key_c = PrefetchKey {
        video_id: "vidHover00C".to_string(),
        ytdl_format: "best".to_string(),
        po_token: None,
        ytdlp_program: resolver
            .resolve_sync(&db)
            .unwrap_or_else(|| "yt-dlp".to_string()),
        js_runtime_deno: resolver.js_runtime_deno_sync(&db),
    };
    assert!(cache.get_at(&key_c, Instant::now()).is_some());

    // 既にキャッシュ済みの C を再ホバーしても再起動しない
    ctrl.on_hover_enter("vidHover00C", &rt);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(calls.lock().unwrap().len(), 1);

    // 2. mpv バックエンド時は一切先読み起動しない
    db.setting_set(crate::mpv::SETTING_PLAYER_BACKEND, "mpv")
        .unwrap();
    ctrl.on_hover_enter("vidHoverMpv", &rt);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    db.setting_set(crate::mpv::SETTING_PLAYER_BACKEND, "ytb-player")
        .unwrap();

    // 3. 同時実行上限 1: A が待機中に B のデバウンスが完了すると A を中断して B を実行
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let started_a = Arc::new(tokio::sync::Notify::new());
    let in_flight_cb = Arc::clone(&in_flight);
    let max_cb = Arc::clone(&max_in_flight);
    let started_a_cb = Arc::clone(&started_a);
    let hook_conc: PrefetchResolverHook = Arc::new(move |key, _| {
        let in_flight = Arc::clone(&in_flight_cb);
        let max_in_flight = Arc::clone(&max_cb);
        let started_a = Arc::clone(&started_a_cb);
        Box::pin(async move {
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight.fetch_max(cur, Ordering::SeqCst);
            let _g = Guard(in_flight);
            if key.video_id == "vidConcAAA1" {
                started_a.notify_one();
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            Ok(make_vod_entry(Duration::from_secs(300), true))
        })
    });
    let ctrl_conc = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver.clone(),
        Arc::clone(&cache),
        hook_conc,
        Duration::from_millis(30),
        Duration::from_millis(200),
        Duration::from_millis(200),
    );
    ctrl_conc.on_hover_enter("vidConcAAA1", &rt);
    tokio::time::timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A started");
    ctrl_conc.on_hover_enter("vidConcBBB2", &rt);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(in_flight.load(Ordering::SeqCst), 0);

    // 4. HTTP 429 検知時はクールダウンに入り、期間中は抑止・経過後は再開
    let rl_calls = Arc::new(AtomicUsize::new(0));
    let rl_calls_cb = Arc::clone(&rl_calls);
    let hook_rl: PrefetchResolverHook = Arc::new(move |_key, _| {
        let n = rl_calls_cb.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if n == 0 {
                Err(PrefetchError::RateLimited)
            } else {
                Ok(make_vod_entry(Duration::from_secs(300), true))
            }
        })
    });
    let ctrl_rl = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver.clone(),
        Arc::clone(&cache),
        hook_rl,
        Duration::from_millis(20),
        Duration::from_millis(150),
        Duration::from_millis(200),
    );
    ctrl_rl.on_hover_enter("vidRateLim1", &rt);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert!(ctrl_rl.is_in_cooldown_for_test());
    assert_eq!(rl_calls.load(Ordering::SeqCst), 1);

    ctrl_rl.on_hover_enter("vidRateLim2", &rt);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(rl_calls.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(120)).await;
    ctrl_rl.on_hover_enter("vidRateLim2", &rt);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(rl_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn wave2a_hover_prefetch_leave_during_blocking_cancel_stale_429_and_reset_backoff() {
    use std::sync::atomic::AtomicUsize;

    let tmp = tempfile::tempdir().unwrap();
    let db = Db::connect(&tmp.path().join("hover-edge.db")).unwrap();
    db.setting_set(crate::mpv::SETTING_PLAYER_BACKEND, "ytb-player")
        .unwrap();
    db.setting_set(SETTING_QUALITY_FORMAT, "best").unwrap();
    let resolver = YtDlpResolver::new(None);
    let cache = Arc::new(ManifestCache::default());
    let rt = tokio::runtime::Handle::current();

    // 1. spawn_blocking 実行中の on_hover_leave で yt-dlp 起動を抑止すること
    let leave_calls = Arc::new(AtomicUsize::new(0));
    let leave_calls_cb = Arc::clone(&leave_calls);
    let hook_leave: PrefetchResolverHook = Arc::new(move |_key, _| {
        leave_calls_cb.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(make_vod_entry(Duration::from_secs(300), true)) })
    });
    let ctrl_leave = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver.clone(),
        Arc::clone(&cache),
        hook_leave,
        Duration::from_millis(15),
        Duration::from_millis(200),
        Duration::from_millis(200),
    );
    let ctrl_leave_hook = Arc::clone(&ctrl_leave);
    ctrl_leave.set_before_resolve_target_for_test(Arc::new(move |vid| {
        ctrl_leave_hook.on_hover_leave(vid);
    }));
    ctrl_leave.on_hover_enter("vidLeaveBlk", &rt);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(leave_calls.load(Ordering::SeqCst), 0);
    assert!(!ctrl_leave.has_pending_debounce_for_test());

    // 2. active_resolve 中の同一動画再ホバー抑止と、別動画 cancel_for_play による即時中断
    let active_started = Arc::new(tokio::sync::Notify::new());
    let active_started_cb = Arc::clone(&active_started);
    let active_calls = Arc::new(AtomicUsize::new(0));
    let active_calls_cb = Arc::clone(&active_calls);
    let hook_cancel: PrefetchResolverHook = Arc::new(move |_key, _| {
        let active_started = Arc::clone(&active_started_cb);
        active_calls_cb.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            active_started.notify_one();
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(make_vod_entry(Duration::from_secs(300), true))
        })
    });
    let ctrl_cancel = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver.clone(),
        Arc::clone(&cache),
        hook_cancel,
        Duration::from_millis(15),
        Duration::from_millis(200),
        Duration::from_millis(200),
    );
    ctrl_cancel.on_hover_enter("vidPlayAct1", &rt);
    tokio::time::timeout(Duration::from_secs(2), active_started.notified())
        .await
        .expect("active started");
    ctrl_cancel.on_hover_enter("vidPlayAct1", &rt);
    assert!(!ctrl_cancel.has_pending_debounce_for_test());
    assert!(ctrl_cancel.has_active_resolve_for_test());
    ctrl_cancel.cancel_for_play("vidOther002");
    assert!(!ctrl_cancel.has_active_resolve_for_test());
    assert_eq!(active_calls.load(Ordering::SeqCst), 1);

    // 3. 旧世代タスクからの HTTP 429 もグローバルクールダウンに入り新世代タスクを中断する
    let started_a = Arc::new(tokio::sync::Notify::new());
    let release_a_429 = Arc::new(tokio::sync::Notify::new());
    let started_a_cb = Arc::clone(&started_a);
    let release_a_cb = Arc::clone(&release_a_429);
    let calls_429 = Arc::new(AtomicUsize::new(0));
    let calls_429_cb = Arc::clone(&calls_429);
    let hook_stale_429: PrefetchResolverHook = Arc::new(move |_key, _| {
        let started_a = Arc::clone(&started_a_cb);
        let release_a = Arc::clone(&release_a_cb);
        calls_429_cb.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            started_a.notify_one();
            release_a.notified().await;
            Err(PrefetchError::RateLimited)
        })
    });
    let ctrl_stale = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver.clone(),
        Arc::clone(&cache),
        hook_stale_429,
        Duration::from_millis(15),
        Duration::from_millis(250),
        Duration::from_millis(200),
    );
    ctrl_stale.on_hover_enter("vidStale42A", &rt);
    tokio::time::timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A started");
    // A の完了直前に別タスク B が active_resolve を上書きし、resolve_gen が進んだ競合を模擬
    let b_aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let b_aborted_cb = Arc::clone(&b_aborted);
    let b_started = Arc::new(tokio::sync::Notify::new());
    let b_started_cb = Arc::clone(&b_started);
    let b_handle = rt.spawn(async move {
        struct AbortFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for AbortFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _flag = AbortFlag(b_aborted_cb);
        b_started_cb.notify_one();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    tokio::time::timeout(Duration::from_secs(2), b_started.notified())
        .await
        .expect("B started");
    ctrl_stale.replace_active_resolve_for_test(
        PrefetchKey {
            video_id: "vidStale42B".to_string(),
            ytdl_format: "best".to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        },
        b_handle.abort_handle(),
    );
    release_a_429.notify_one();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(ctrl_stale.is_in_cooldown_for_test());
    assert!(
        b_aborted.load(Ordering::SeqCst),
        "旧世代 429 受信時に新世代 active_resolve も中断されること"
    );
    assert!(!ctrl_stale.has_active_resolve_for_test());
    ctrl_stale.on_hover_enter("vidStale42C", &rt);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls_429.load(Ordering::SeqCst), 1);

    // 4. reset_on_settings_change() で失敗バックオフが即解除されること
    let fail_calls = Arc::new(AtomicUsize::new(0));
    let fail_calls_cb = Arc::clone(&fail_calls);
    let hook_fail: PrefetchResolverHook = Arc::new(move |_key, _| {
        let n = fail_calls_cb.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if n == 0 {
                Err(PrefetchError::Exit(1))
            } else {
                Ok(make_vod_entry(Duration::from_secs(300), true))
            }
        })
    });
    let ctrl_reset = hover::HoverPrefetchController::new_for_test(
        db.clone(),
        resolver,
        Arc::clone(&cache),
        hook_fail,
        Duration::from_millis(15),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );
    ctrl_reset.on_hover_enter("vidResetBf1", &rt);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(fail_calls.load(Ordering::SeqCst), 1);
    // バックオフ中は再実行しない
    ctrl_reset.on_hover_enter("vidResetBf1", &rt);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(fail_calls.load(Ordering::SeqCst), 1);
    // 設定変更リセット後は即再実行できる
    ctrl_reset.reset_on_settings_change();
    ctrl_reset.on_hover_enter("vidResetBf1", &rt);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(fail_calls.load(Ordering::SeqCst), 2);
}
