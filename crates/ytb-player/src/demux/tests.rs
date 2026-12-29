use super::control::*;
use super::open::*;
use super::queue::*;
use super::reconnect::*;
use super::*;
use crate::model::StreamSource;
use ffmpeg::Packet;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

static TEST_CLIP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempTestFile {
    path: PathBuf,
}

impl TempTestFile {
    fn new(suffix: &str) -> Self {
        let seq = TEST_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ytb-player-demux-test-{}-{seq}.{suffix}",
            std::process::id()
        ));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) fn ffmpeg_executable() -> PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.ffmpeg-cache")
                .join(if cfg!(windows) { "windows" } else { "linux" })
                .join("ffmpeg")
        });
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    root.join("bin").join(exe)
}

fn generate_av_clip(path: &Path) {
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64:r=10:d=0.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=0.2",
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv420p",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "テスト用映像・音声クリップ生成に失敗");
}

fn drain_until_eof(stream: &DemuxPacketStream) {
    loop {
        match stream.pop() {
            Some(DemuxEvent::Eof) => break,
            Some(DemuxEvent::Error(err)) => panic!("テストクリップの demux に失敗: {err}"),
            Some(_) => {}
            None => panic!("EOF 到達前にストリームが閉じられた"),
        }
    }
}

#[test]
fn v42_zc_009_dash_shared_packet_memory_reserves_audio_budget_when_video_fills_first() {
    let total = 16 * 1024;
    let audio_reserve = audio_stream_sub_capacity(total);
    let video_cap = total.saturating_sub(audio_reserve).max(1);
    let shared = Arc::new(SharedPacketMemory::new(total));
    let video_stream = DemuxPacketStream::new(Arc::clone(&shared), Some(video_cap));
    let audio_stream = DemuxPacketStream::new(Arc::clone(&shared), Some(audio_reserve));
    let cancel = AtomicBool::new(false);
    let interrupt = AtomicBool::new(false);

    // 映像側が自身のサブ上限（total - audio_reserve）まで先に埋め切る
    let mut video_pushed = 0_usize;
    while video_stream.inner.lock().unwrap().used_bytes + 2048 + PACKET_ACCOUNTING_OVERHEAD
        <= video_cap
    {
        assert!(video_stream.push_packet(Packet::new(2048), &cancel, &interrupt, None, None));
        video_pushed += 1;
    }
    assert!(video_pushed > 0);

    // 音声側は予約枠（および空キュー時の最低 1 パケット保証）で確実に先読みできること
    assert!(audio_stream.push_packet(Packet::new(1024), &cancel, &interrupt, None, None));
    assert!(audio_stream.inner.lock().unwrap().used_bytes >= 1024);
}

#[test]
fn dash_cap_01_open_with_selection_and_memory_wires_video_and_audio_sub_limits() {
    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());

    let total = 16 * 1024;
    let audio_reserve = audio_stream_sub_capacity(total);
    let video_cap = total.saturating_sub(audio_reserve).max(1);
    let shared = Arc::new(SharedPacketMemory::new(total));

    let video_opened = SharedPacketDemuxer::open_with_selection_and_memory(
        input.clone(),
        None,
        total,
        Arc::clone(&shared),
        true,
        false,
        StreamCapacityLimits {
            video: Some(video_cap),
            audio: None,
        },
        DemuxLiveConfig::default(),
    )
    .expect("DASH 分離映像のオープンに成功すること");
    let audio_opened = SharedPacketDemuxer::open_with_selection_and_memory(
        input.clone(),
        None,
        total,
        Arc::clone(&shared),
        false,
        true,
        StreamCapacityLimits {
            video: None,
            audio: Some(audio_reserve),
        },
        DemuxLiveConfig::default(),
    )
    .expect("DASH 分離音声のオープンに成功すること");

    let video_stream = video_opened
        .demuxer
        .video_stream()
        .expect("映像ストリームが生成されていること");
    assert_eq!(video_stream.stream_capacity_bytes, Some(video_cap));
    assert!(video_opened.demuxer.audio_stream().is_none());

    let audio_stream = audio_opened
        .demuxer
        .audio_stream()
        .expect("音声ストリームが生成されていること");
    assert!(audio_opened.demuxer.video_stream().is_none());
    assert_eq!(audio_stream.stream_capacity_bytes, Some(audio_reserve));

    // 0 指定時は DemuxPacketStream::new 側で max(1) 正規化されること
    let zero_limit_opened = SharedPacketDemuxer::open_with_selection_and_memory(
        input,
        None,
        total,
        Arc::new(SharedPacketMemory::new(total)),
        true,
        false,
        StreamCapacityLimits {
            video: Some(0),
            audio: None,
        },
        DemuxLiveConfig::default(),
    )
    .expect("上限 0 指定の映像オープンに成功すること");
    assert_eq!(
        zero_limit_opened
            .demuxer
            .video_stream()
            .expect("映像ストリームが生成されていること")
            .stream_capacity_bytes,
        Some(1)
    );

    video_opened.demuxer.stop();
    audio_opened.demuxer.stop();
    zero_limit_opened.demuxer.stop();
}

#[test]
fn dash_cap_02_open_with_selection_preserves_muxed_and_single_stream_limits() {
    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());
    let total = 16 * 1024;

    let muxed = SharedPacketDemuxer::open_with_selection(input.clone(), None, total, true, true)
        .expect("単一コンテナ多重化のオープンに成功すること");
    assert_eq!(
        muxed
            .demuxer
            .video_stream()
            .expect("映像ストリームが存在すること")
            .stream_capacity_bytes,
        None
    );
    assert_eq!(
        muxed
            .demuxer
            .audio_stream()
            .expect("音声ストリームが存在すること")
            .stream_capacity_bytes,
        None
    );

    let video_only =
        SharedPacketDemuxer::open_with_selection(input.clone(), None, total, true, false)
            .expect("映像単独オープンに成功すること");
    assert_eq!(
        video_only
            .demuxer
            .video_stream()
            .expect("映像ストリームが存在すること")
            .stream_capacity_bytes,
        None
    );
    assert!(video_only.demuxer.audio_stream().is_none());

    let audio_only = SharedPacketDemuxer::open_with_selection(input, None, total, false, true)
        .expect("音声単独オープンに成功すること");
    assert!(audio_only.demuxer.video_stream().is_none());
    assert_eq!(
        audio_only
            .demuxer
            .audio_stream()
            .expect("音声ストリームが存在すること")
            .stream_capacity_bytes,
        Some(audio_stream_sub_capacity(total))
    );

    muxed.demuxer.stop();
    video_only.demuxer.stop();
    audio_only.demuxer.stop();
}

#[test]
fn dash_cap_03_open_with_selection_and_memory_shared_budget_reserves_audio_when_video_full() {
    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());

    let total = 16 * 1024;
    let audio_reserve = audio_stream_sub_capacity(total);
    let video_cap = total.saturating_sub(audio_reserve).max(1);
    let shared = Arc::new(SharedPacketMemory::new(total));

    let video_opened = SharedPacketDemuxer::open_with_selection_and_memory(
        input.clone(),
        None,
        total,
        Arc::clone(&shared),
        true,
        false,
        StreamCapacityLimits {
            video: Some(video_cap),
            audio: None,
        },
        DemuxLiveConfig::default(),
    )
    .expect("DASH 分離映像のオープンに成功すること");
    let audio_opened = SharedPacketDemuxer::open_with_selection_and_memory(
        input,
        None,
        total,
        Arc::clone(&shared),
        false,
        true,
        StreamCapacityLimits {
            video: None,
            audio: Some(audio_reserve),
        },
        DemuxLiveConfig::default(),
    )
    .expect("DASH 分離音声のオープンに成功すること");

    let video_stream = video_opened
        .demuxer
        .video_stream()
        .expect("映像ストリームが存在すること");
    let audio_stream = audio_opened
        .demuxer
        .audio_stream()
        .expect("音声ストリームが存在すること");

    // 初期ファイル読込分を EOF まで吸い出して demux スレッドを静止させる
    drain_until_eof(&video_stream);
    drain_until_eof(&audio_stream);

    let cancel = AtomicBool::new(false);
    let interrupt = AtomicBool::new(false);

    // 映像側を自身のサブ上限（total - audio_reserve）まで満杯にする
    let mut video_pushed = 0_usize;
    while video_stream.inner.lock().unwrap().used_bytes + 2048 + PACKET_ACCOUNTING_OVERHEAD
        <= video_cap
    {
        assert!(video_stream.push_packet(Packet::new(2048), &cancel, &interrupt, None, None));
        video_pushed += 1;
    }
    assert!(video_pushed > 0);
    let full_video_bytes = video_stream.inner.lock().unwrap().used_bytes;
    assert!(full_video_bytes <= video_cap);

    // 映像サブ上限を超える追加パケットは共有総予算に空きがあっても待機すること
    let (done_tx, done_rx) = mpsc::channel();
    let push_finished = Arc::new(AtomicBool::new(false));
    let video_stream_for_thread = Arc::clone(&video_stream);
    let push_finished_for_thread = Arc::clone(&push_finished);
    let overflow_packet = Packet::new(2048);
    let overflow_pusher = thread::spawn(move || {
        let thread_cancel = AtomicBool::new(false);
        let thread_interrupt = AtomicBool::new(false);
        let ok = video_stream_for_thread.push_packet(
            overflow_packet,
            &thread_cancel,
            &thread_interrupt,
            None,
            None,
        );
        push_finished_for_thread.store(true, Ordering::Release);
        video_stream_for_thread.notify_budget_wait_observer();
        let _ = done_tx.send(ok);
    });
    assert!(
        video_stream.wait_until_stream_budget_blocked(1, &push_finished, Duration::from_secs(5),),
        "映像サブ上限超過の追加パケットが wait_stream_budget で待機状態に入ること"
    );

    // 映像先読み満杯のまま、音声側へ予約枠内で複数パケット（非空時の 2 パケット目を含む）を投入できること
    assert!(audio_stream.push_packet(Packet::new(1024), &cancel, &interrupt, None, None));
    assert!(audio_stream.push_packet(Packet::new(1024), &cancel, &interrupt, None, None));
    assert!(audio_stream.inner.lock().unwrap().used_bytes >= 2 * 1024);

    // 映像側を消費するまでは映像サブ上限を超過しないこと
    assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert_eq!(
        video_stream.inner.lock().unwrap().used_bytes,
        full_video_bytes
    );

    // 映像を 1 パケット消費すると待機していた映像投入が再開して完了すること
    assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));
    assert!(done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("映像解放後に待機パケット投入が完了すること"));
    overflow_pusher
        .join()
        .expect("超過投入スレッドが正常終了すること");

    video_opened.demuxer.stop();
    audio_opened.demuxer.stop();
}

#[test]
fn direct_manifest_probe_options_tuned_by_role_height_hls_and_overrides() {
    let make_source = |url: &str, protocol: &str, ext: &str, height: Option<u32>| StreamSource {
        url: url.to_string(),
        format_id: String::new(),
        protocol: protocol.to_string(),
        extension: ext.to_string(),
        headers: BTreeMap::new(),
        codec: String::new(),
        width: None,
        height,
        fps: Some(60.0),
    };

    let audio_src = make_source(
        "https://rr1---sn-test.googlevideo.com/videoplayback?itag=251",
        "https",
        "webm",
        None,
    );
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(&mut opts, &audio_src, false, true, false);
    assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
    assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));
    assert_eq!(opts.get("probesize").map(String::as_str), Some("131072"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("200000")
    );

    let video_1080 = make_source(
        "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
        "https",
        "mp4",
        Some(1080),
    );
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(&mut opts, &video_1080, true, false, false);
    assert_eq!(opts.get("probesize").map(String::as_str), Some("262144"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("200000")
    );

    let video_4k = make_source(
        "https://rr1---sn-test.googlevideo.com/videoplayback?itag=313",
        "https",
        "webm",
        Some(2160),
    );
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(&mut opts, &video_4k, true, false, false);
    assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));

    let video_unknown = make_source(
        "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
        "https",
        "mp4",
        None,
    );
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(&mut opts, &video_unknown, true, false, false);
    assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));

    // HLS は直接単一ストリームプローブ対象外
    let hls = make_source(
        "https://manifest.googlevideo.com/api/manifest/hls_playlist/index.m3u8",
        "m3u8_native",
        "mp4",
        Some(1080),
    );
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(&mut opts, &hls, true, false, false);
    assert!(opts.is_empty());

    // 明示 lavf_options は上書きされない
    let mut opts = BTreeMap::from([
        ("probesize".to_string(), "524288".to_string()),
        ("tcp_nodelay".to_string(), "0".to_string()),
    ]);
    apply_direct_manifest_probe_options(&mut opts, &video_1080, true, false, false);
    assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
    assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("0"));
    assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));
}

#[test]
fn direct_manifest_probe_options_combined_stream_height_live_and_fps_guards() {
    let make_combined = |height: Option<u32>, fps: Option<f64>| StreamSource {
        url: "https://rr1---sn-test.googlevideo.com/videoplayback?itag=22".to_string(),
        format_id: "22".to_string(),
        protocol: "https".to_string(),
        extension: "mp4".to_string(),
        headers: BTreeMap::new(),
        codec: "avc1".to_string(),
        width: None,
        height,
        fps,
    };

    // <=1080p VOD・fps あり
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(
        &mut opts,
        &make_combined(Some(1080), Some(30.0)),
        true,
        true,
        false,
    );
    assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
    assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("500000")
    );
    assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));

    // <=1080p VOD・fps なし（fpsprobesize=0 は付与しない）
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(
        &mut opts,
        &make_combined(Some(720), None),
        true,
        true,
        false,
    );
    assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
    assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("500000")
    );
    assert_eq!(opts.get("fpsprobesize"), None);

    // 4K (>1080p) VOD・fps あり（probesize は 1048576 を維持）
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(
        &mut opts,
        &make_combined(Some(2160), Some(60.0)),
        true,
        true,
        false,
    );
    assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
    assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("500000")
    );
    assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));

    // 解像度不明（None / 0）VOD（probesize=1048576, analyzeduration=1000000）
    for height in [None, Some(0)] {
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(
            &mut opts,
            &make_combined(height, None),
            true,
            true,
            false,
        );
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("1000000")
        );
        assert_eq!(opts.get("fpsprobesize"), None);
    }

    // ライブ配信（1080p でも analyzeduration=1000000）
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(
        &mut opts,
        &make_combined(Some(1080), Some(60.0)),
        true,
        true,
        true,
    );
    assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
    assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("1000000")
    );
    assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));

    // ライブ配信 4K（probesize=1048576, analyzeduration=1000000）
    let mut opts = BTreeMap::new();
    apply_direct_manifest_probe_options(
        &mut opts,
        &make_combined(Some(2160), None),
        true,
        true,
        true,
    );
    assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));
    assert_eq!(
        opts.get("analyzeduration").map(String::as_str),
        Some("1000000")
    );
    assert_eq!(opts.get("fpsprobesize"), None);
}

#[test]
fn live_pts_anchor_defers_origin_and_resyncs_across_reconnect_epochs() {
    let anchor = LivePtsAnchor::new(0.0);
    // 非有限値はアンカーを汚染せず None を返す
    assert!(anchor.normalize(f64::NAN).is_none());
    assert!(anchor.normalize(f64::INFINITY).is_none());

    // DVR 窓を持つ HLS で初回パケットが 3600.0 秒から届いた場合、0.0 秒基準へ正規化される
    let (ep0, first_video) = anchor.normalize(3600.0).expect("finite pts");
    assert_eq!(ep0, 0);
    assert!((first_video - 0.0).abs() < 1e-6);

    // 共有している音声側も同一アンカーで連続した PTS を得る
    let (ep0_audio, first_audio) = anchor.normalize(3600.25).expect("finite pts");
    assert_eq!(ep0_audio, 0);
    assert!((first_audio - 0.25).abs() < 1e-6);

    // 再生進行に伴い master_seconds が 42.5 秒まで進んだあと再接続が発生
    anchor.update_master_seconds(42.5);
    let ep1 = anchor.begin_resync(None);
    assert_eq!(ep1, 1);

    // 再接続後の新ストリームが全く別タイムライン（raw PTS = 10.0 秒）から始まっても
    // 現在の master_seconds (42.5 秒) へ滑らかに接続される
    let (ep1_obs, resumed) = anchor.normalize(10.0).expect("finite pts");
    assert_eq!(ep1_obs, 1);
    assert!((resumed - 42.5).abs() < 1e-6);
    let (_, next_frame) = anchor.normalize(10.5).expect("finite pts");
    assert!((next_frame - 43.0).abs() < 1e-6);

    // resync_if_epoch は古いエポックでは再同期せず新エポックで正規化する
    let (ep_stale, stale_pts, did_resync) = anchor.resync_if_epoch(0, 11.0).expect("finite pts");
    assert_eq!(ep_stale, 1);
    assert!(!did_resync);
    assert!((stale_pts - 43.5).abs() < 1e-6);

    // 現行エポック一致時はエポックを進めて現在の master_seconds へ再アンカーする
    anchor.update_master_seconds(50.0);
    let (ep2, resynced_pts, did_resync) = anchor.resync_if_epoch(1, 900.0).expect("finite pts");
    assert_eq!(ep2, 2);
    assert!(did_resync);
    assert!((resynced_pts - 50.0).abs() < 1e-6);
    assert!(anchor.resync_if_epoch(2, f64::NAN).is_none());
}

#[test]
fn live_demux_open_forces_zero_duration_despite_probed_dvr_window() {
    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());

    let vod = SharedPacketDemuxer::open_with_selection(input.clone(), None, 64 * 1024, true, true)
        .expect("VOD オープンに成功すること");
    assert!(vod.duration_seconds > 0.0);
    vod.demuxer.stop();

    let anchor = Arc::new(LivePtsAnchor::new(0.0));
    let live = SharedPacketDemuxer::open_with_selection_and_live(
        input,
        None,
        64 * 1024,
        true,
        true,
        DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(anchor),
            reconnect_signal: None,
        },
    )
    .expect("ライブオープンに成功すること");
    assert_eq!(live.duration_seconds, 0.0);
    live.demuxer.stop();
}

#[test]
fn jtl_01_live_pts_anchor_begin_resync_for_jump_is_idempotent_per_jump_id() {
    let anchor = LivePtsAnchor::new(0.0);
    let (ep0, first) = anchor.normalize(1200.0).expect("finite pts");
    assert_eq!(ep0, 0);
    assert!((first - 0.0).abs() < 1e-6);

    // jump_id == 0 は無視されエポックを進めない
    assert_eq!(anchor.begin_resync_for_jump(0, Some(15.0)), (0, false));

    // 同一 jump_id=1 は最初の呼び出しだけエポックを進め、2 回目は冪等に何もしない
    assert_eq!(anchor.begin_resync_for_jump(1, Some(42.5)), (1, true));
    assert_eq!(anchor.begin_resync_for_jump(1, Some(99.0)), (1, false));
    assert!((anchor.master_seconds() - 42.5).abs() < 1e-6);

    // 再同期後の初回パケットは target_master_seconds (42.5) 基準へ正規化される
    let (ep1, resumed) = anchor.normalize(500.0).expect("finite pts");
    assert_eq!(ep1, 1);
    assert!((resumed - 42.5).abs() < 1e-6);
    let (_, next) = anchor.normalize(501.25).expect("finite pts");
    assert!((next - 43.75).abs() < 1e-6);

    // 新しい jump_id=2 で再びエポックが進み別タイムラインへ追従する
    assert_eq!(anchor.begin_resync_for_jump(2, Some(60.0)), (2, true));
    let (ep2, jumped) = anchor.normalize(10.0).expect("finite pts");
    assert_eq!(ep2, 2);
    assert!((jumped - 60.0).abs() < 1e-6);
}

#[test]
fn jtl_02_shared_packet_demuxer_jump_to_live_discards_old_packets_and_emits_live_jump() {
    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());

    // ライブ設定の demuxer は旧パケットを破棄し DemuxEvent::LiveJump を配信する
    let anchor = Arc::new(LivePtsAnchor::new(0.0));
    let live = SharedPacketDemuxer::open_with_selection_and_live(
        input.clone(),
        None,
        64 * 1024,
        true,
        true,
        DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(anchor),
            reconnect_signal: None,
        },
    )
    .expect("ライブオープンに成功すること");
    let video_stream = live.demuxer.video_stream().expect("video stream");
    let audio_stream = live.demuxer.audio_stream().expect("audio stream");
    assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));
    assert!(matches!(audio_stream.pop(), Some(DemuxEvent::Packet(_))));

    let next_gen = live
        .demuxer
        .jump_to_live(7, 33.5)
        .expect("ライブ復帰に成功すること");
    assert_eq!(next_gen, 1);
    assert_eq!(live.demuxer.generation().load(Ordering::Acquire), 1);

    let video_event = video_stream.pop().expect("video live jump event");
    assert!(matches!(
        video_event,
        DemuxEvent::LiveJump {
            generation: 1,
            jump_id: 7,
            target_master_seconds,
        } if (target_master_seconds - 33.5).abs() < 1e-6
    ));
    let audio_event = audio_stream.pop().expect("audio live jump event");
    assert!(matches!(
        audio_event,
        DemuxEvent::LiveJump {
            generation: 1,
            jump_id: 7,
            target_master_seconds,
        } if (target_master_seconds - 33.5).abs() < 1e-6
    ));
    assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));
    live.demuxer.stop();

    // VOD 設定の demuxer ではエラーとなり世代もストリームも破壊しない
    let vod = SharedPacketDemuxer::open_with_selection(input, None, 64 * 1024, true, true)
        .expect("VOD オープンに成功すること");
    let vod_video = vod.demuxer.video_stream().expect("vod video stream");
    assert!(matches!(vod_video.pop(), Some(DemuxEvent::Packet(_))));
    assert!(vod.demuxer.jump_to_live(1, 10.0).is_err());
    assert_eq!(vod.demuxer.generation().load(Ordering::Acquire), 0);
    // エラー後に DemuxEvent::Error でストリームが汚染されていないこと
    assert!(!matches!(vod_video.pop(), Some(DemuxEvent::Error(_))));
    vod.demuxer.stop();
}

#[test]
fn jtl_10_jump_to_live_timeout_aborts_reopen_and_does_not_commit_late_live_jump() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let payload = std::fs::read(clip.path()).expect("read clip");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let stall_reopen = Arc::new(AtomicBool::new(false));
    let stop_server = Arc::new(AtomicBool::new(false));
    let (reopen_seen_tx, reopen_seen_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let stall_clone = Arc::clone(&stall_reopen);
    let stop_clone = Arc::clone(&stop_server);
    let server_join = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_clone.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = stream else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            if stall_clone.load(Ordering::Acquire) {
                let _ = reopen_seen_tx.send(());
                // タイムアウト発生後に解放された時点で 200 OK を返しても
                // aborted により遅延 LiveJump がコミットされないことを検証する
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&payload);
            let _ = stream.flush();
        }
    });

    let input = MediaInput::remote(
        format!("http://{addr}/live.mkv"),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let anchor = Arc::new(LivePtsAnchor::new(0.0));
    let live = SharedPacketDemuxer::open_with_selection_and_live(
        input,
        None,
        64 * 1024,
        true,
        true,
        DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(anchor),
            reconnect_signal: None,
        },
    )
    .expect("初期ライブオープンに成功すること");
    let video_stream = live.demuxer.video_stream().expect("video stream");
    assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));

    // 次回の reopen_input を停滞させた状態で短いタイムアウト付き jump_to_live を実行する
    stall_reopen.store(true, Ordering::Release);
    let err = live
        .demuxer
        .jump_to_live_with_timeout(1, 30.0, Duration::from_millis(120));
    assert!(err.is_err(), "停滞した reopen_input がタイムアウトすること");
    let _ = reopen_seen_rx.recv_timeout(Duration::from_secs(2));
    // サーバ応答を解放しても、中断済み要求が世代更新や LiveJump をコミットしないこと
    let _ = release_tx.send(());

    // 念のため次回の即時失敗（または停止）まで制御チャネル処理が一巡したことを確認する
    live.demuxer.stop();
    assert_eq!(
        live.demuxer.generation().load(Ordering::Acquire),
        0,
        "タイムアウト後に遅延 LiveJump が世代を進めてはならない"
    );
    while let Some(ev) = video_stream.pop() {
        assert!(
            !matches!(ev, DemuxEvent::LiveJump { .. }),
            "タイムアウト済み要求から DemuxEvent::LiveJump が送出されてはならない"
        );
    }

    stop_server.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server_join.join();
}

#[test]
fn i474_p2_03_ffmpeg_input_options_sets_bounded_reconnect_for_non_hls_remote_only() {
    let non_hls = MediaInput::remote(
        "HTTPS://rr1.googlevideo.com/videoplayback?id=1".to_string(),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let opts = ffmpeg_input_options(&non_hls);
    assert_eq!(opts.get("reconnect"), Some("1"));
    assert_eq!(opts.get("reconnect_on_network_error"), Some("1"));
    assert_eq!(opts.get("reconnect_delay_max"), Some("2"));
    assert_eq!(opts.get("reconnect_max_retries"), Some("2"));
    assert_eq!(opts.get("reconnect_streamed"), None);
    assert_eq!(opts.get("reconnect_at_eof"), None);

    // 明示指定された lavf_options は既定値で上書きしない
    let mut custom_lavf = BTreeMap::new();
    custom_lavf.insert("reconnect_max_retries".to_string(), "0".to_string());
    let overridden = MediaInput::remote(
        "http://127.0.0.1:8080/video.webm".to_string(),
        BTreeMap::new(),
        custom_lavf,
    );
    let overridden_opts = ffmpeg_input_options(&overridden);
    assert_eq!(overridden_opts.get("reconnect_max_retries"), Some("0"));
    assert_eq!(overridden_opts.get("reconnect"), Some("1"));

    // HLS（大文字拡張子・クエリ付きを含む）には自動補完しない
    let hls = MediaInput::remote(
        "https://example.com/live/INDEX.M3U8?token=abc".to_string(),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let hls_opts = ffmpeg_input_options(&hls);
    assert_eq!(hls_opts.get("reconnect"), None);
    assert_eq!(hls_opts.get("reconnect_max_retries"), None);

    // ローカル入力には自動補完しない
    let local = MediaInput::local(Path::new("clip.mkv"));
    let local_opts = ffmpeg_input_options(&local);
    assert_eq!(local_opts.get("reconnect"), None);
}

#[test]
fn i474_p2_04_reconnect_tracker_high_water_progress_reset_and_cap() {
    // VOD: 高水位 + 2.0s 未満の進行ではリセットされず MAX_RECONNECT_EPISODES で止まる
    let mut vod = ReconnectTracker::default();
    assert_eq!(vod.begin_episode(Some(10.0), 0.0), Some(10.0));
    assert_eq!(vod.episodes, 1);
    // 終端付近のような小幅前進（+0.4s）ではリセットしない
    assert!(!vod.note_packet_progress(false, Some(10.4)));
    assert_eq!(vod.episodes, 1);
    // 再接続直後に PTS 未取得（None）で即再切断しても古い fallback(0.0) へ巻き戻らない
    assert_eq!(vod.begin_episode(None, 0.0), Some(10.0));
    assert_eq!(vod.episodes, 2);
    // 上限到達時は開始不可
    assert_eq!(vod.begin_episode(Some(10.8), 0.0), None);
    // 高水位 + 2.0s 以上前進するとリセットされる
    assert!(vod.note_packet_progress(false, Some(12.0)));
    assert_eq!(vod.episodes, 0);
    assert_eq!(vod.high_water_sec, None);

    // Live: 64 パケット読んでも高水位 + 2.0s 未満ならリセットしない（同一破損セグメント再取得対策）
    let mut live = ReconnectTracker::default();
    assert_eq!(live.begin_episode(Some(50.0), 0.0), Some(50.0));
    for _ in 0..RECONNECT_PROGRESS_RESET_PACKETS {
        assert!(!live.note_packet_progress(true, Some(51.5)));
    }
    assert_eq!(live.episodes, 1);
    // 2.0s 超かつ 64 パケット以上ならリセットされる
    assert!(live.note_packet_progress(true, Some(52.0)));
    assert_eq!(live.episodes, 0);

    // PTS 欠損ストリームのみ 64 パケットで代替リセット
    let mut no_pts = ReconnectTracker::default();
    assert_eq!(no_pts.begin_episode(None, 0.0), Some(0.0));
    for _ in 0..(RECONNECT_PROGRESS_RESET_PACKETS - 1) {
        assert!(!no_pts.note_packet_progress(false, None));
    }
    assert!(no_pts.note_packet_progress(false, None));
    assert_eq!(no_pts.episodes, 0);
}

#[test]
fn i474_p2_05_wait_reconnect_backoff_interrupts_within_200ms() {
    let cancel = Arc::new(AtomicBool::new(false));
    let interrupt = Arc::new(AtomicBool::new(false));

    let cancel_trigger = Arc::clone(&cancel);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        cancel_trigger.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let outcome = wait_reconnect_backoff(Duration::from_millis(750), &cancel, &interrupt);
    let elapsed = started.elapsed();
    let _ = trigger.join();
    assert_eq!(outcome, BackoffWaitResult::Cancelled);
    assert!(
        elapsed < Duration::from_millis(200),
        "cancel response exceeded 200ms: {:?}",
        elapsed
    );

    cancel.store(false, Ordering::Release);
    let interrupt_trigger = Arc::clone(&interrupt);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        interrupt_trigger.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let outcome = wait_reconnect_backoff(Duration::from_millis(750), &cancel, &interrupt);
    let elapsed = started.elapsed();
    let _ = trigger.join();
    assert_eq!(outcome, BackoffWaitResult::Interrupted);
    assert!(
        elapsed < Duration::from_millis(200),
        "interrupt response exceeded 200ms: {:?}",
        elapsed
    );
}

fn generate_long_av_clip(path: &Path, duration_seconds: f64) {
    let dur = format!("{duration_seconds:.2}");
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=blue:s=64x64:r=10:d={dur}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=44100:duration={dur}"),
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv420p",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "テスト用映像・音声クリップ生成に失敗");
}

#[test]
fn i474_p2_06_demux_reconnects_after_transient_503_and_aborts_immediately_on_403_and_410() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    let clip = TempTestFile::new("mkv");
    generate_long_av_clip(clip.path(), 1.5);
    let payload = std::fs::read(clip.path()).expect("read clip");
    let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

    // (a) 初回途中切断 -> 503 -> 200 OK でバックオフ再接続し EOF まで完走する
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_srv = Arc::clone(&hits);
        let stop_srv = Arc::clone(&stop);
        let payload_srv = payload.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.read(&mut buf);
                let req = String::from_utf8_lossy(&buf);
                let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                if hit == 0 {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload_srv[..cut_at]);
                    let _ = stream.flush();
                } else if hit == 1 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = stream.flush();
                } else {
                    // Range リクエストがあれば対応し、なければ全量返す
                    let start = req
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            let rest = lower.strip_prefix("range: bytes=")?;
                            rest.split('-').next()?.parse::<usize>().ok()
                        })
                        .unwrap_or(0)
                        .min(payload_srv.len());
                    let slice = &payload_srv[start..];
                    let header = if start > 0 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            start,
                            payload_srv.len().saturating_sub(1),
                            payload_srv.len(),
                            slice.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    };
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(slice);
                    let _ = stream.flush();
                }
            }
        });

        // demux.rs 第 2 段バックオフを直接検証するため FFmpeg 内部 reconnect は無効化する
        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
            .expect("open remote stream");
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let audio_join = thread::spawn(move || {
            while let Some(ev) = audio.pop() {
                if matches!(ev, DemuxEvent::Eof | DemuxEvent::Error(_)) {
                    break;
                }
            }
        });
        let mut saw_reconnect = false;
        let mut saw_eof = false;
        loop {
            match video.pop() {
                Some(DemuxEvent::Reconnect { .. }) => saw_reconnect = true,
                Some(DemuxEvent::Eof) => {
                    saw_eof = true;
                    break;
                }
                Some(DemuxEvent::Error(err)) => {
                    panic!("503 後の再接続で回復せずエラー終了した: {err}");
                }
                Some(_) => {}
                None => break,
            }
        }
        opened.demuxer.stop();
        let _ = audio_join.join();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();
        assert!(
            saw_reconnect,
            "503 後のバックオフ再接続で Reconnect が発行されること"
        );
        assert!(saw_eof, "再接続後に EOF まで完走すること");
        assert!(
            hits.load(Ordering::Acquire) >= 3,
            "初回切断 + 503 + 200 の 3 回以上の接続が発生すること"
        );
    }

    // (b) 410 Gone と (c) 403 Forbidden はバックオフ再試行せず 1 回の再オープンで即打ち切る
    for (status_line, label) in [
        ("HTTP/1.1 410 Gone", "410"),
        ("HTTP/1.1 403 Forbidden", "403"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_srv = Arc::clone(&hits);
        let stop_srv = Arc::clone(&stop);
        let payload_srv = payload.clone();
        let status_owned = status_line.to_string();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.read(&mut buf);
                let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                if hit == 0 {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload_srv[..cut_at]);
                    let _ = stream.flush();
                } else {
                    let response =
                        format!("{status_owned}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            }
        });

        let fake_sig = ["SECRET", "123"].concat();
        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        let input = MediaInput::remote(
            format!("http://{addr}/stream.mkv?sig={fake_sig}"),
            BTreeMap::new(),
            lavf,
        );
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
            .expect("open remote stream");
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let audio_join = thread::spawn(move || {
            while let Some(ev) = audio.pop() {
                if matches!(ev, DemuxEvent::Eof | DemuxEvent::Error(_)) {
                    break;
                }
            }
        });
        let mut error_message = None;
        loop {
            match video.pop() {
                Some(DemuxEvent::Error(err)) => {
                    error_message = Some(err);
                    break;
                }
                Some(DemuxEvent::Eof) | None => break,
                Some(_) => {}
            }
        }
        opened.demuxer.stop();
        let _ = audio_join.join();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();
        let error_message = error_message
            .unwrap_or_else(|| panic!("HTTP {label} で DemuxEvent::Error が送出されること"));
        assert!(
            !error_message.contains(&fake_sig),
            "エラー文言に秘密情報が漏洩していないこと: {error_message}"
        );
        assert!(
            !error_message.contains("回試行"),
            "HTTP {label} は 3 回バックオフ完走せず即打ち切りされること: {error_message}"
        );
        assert_eq!(
            hits.load(Ordering::Acquire),
            2,
            "HTTP {label} は初回接続 + 1 回目の再オープンのみで打ち切られること"
        );
    }
}

#[test]
fn i474_p2_07_demux_stop_during_reconnect_backoff_completes_within_200ms() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    let clip = TempTestFile::new("mkv");
    generate_long_av_clip(clip.path(), 1.5);
    let payload = std::fs::read(clip.path()).expect("read clip");
    let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (retry_hit_tx, retry_hit_rx) = mpsc::channel::<usize>();
    let hits_srv = Arc::clone(&hits);
    let stop_srv = Arc::clone(&stop);
    let payload_srv = payload.clone();
    let server = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_srv.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = stream else {
                break;
            };
            let mut buf = [0u8; 2048];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut buf);
            let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
            if hit == 0 {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload_srv[..cut_at]);
                let _ = stream.flush();
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                let _ = retry_hit_tx.send(hit);
            }
        }
    });

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
    let opened = SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
        .expect("open remote stream");
    let video = opened.demuxer.video_stream().expect("video stream");
    let audio = opened.demuxer.audio_stream().expect("audio stream");
    let drain_video = thread::spawn(move || while video.pop().is_some() {});
    let drain_audio = thread::spawn(move || while audio.pop().is_some() {});

    // 2 回目の 503（250ms バックオフ後 -> 次は 750ms バックオフ待機へ入る）を確実に待つ
    assert_eq!(
        retry_hit_rx.recv_timeout(Duration::from_secs(3)),
        Ok(1),
        "1 回目の再接続試行 (0ms) が到達すること"
    );
    assert_eq!(
        retry_hit_rx.recv_timeout(Duration::from_secs(3)),
        Ok(2),
        "2 回目の再接続試行 (250ms) が到達すること"
    );
    let started = Instant::now();
    opened.demuxer.stop();
    let elapsed = started.elapsed();

    let _ = drain_video.join();
    let _ = drain_audio.join();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert!(
        elapsed < Duration::from_millis(200),
        "750ms バックオフ待機中の stop() が 200ms 以内に完了すること: {:?}",
        elapsed
    );
}

#[test]
fn i474_r1_01_pop_control_or_wait_retains_packet_budget_and_wakes_on_seek_or_close() {
    let shared = Arc::new(SharedPacketMemory::new(16 * 1024));
    let stream = Arc::new(DemuxPacketStream::new(Arc::clone(&shared), None));
    let cancel = Arc::new(AtomicBool::new(false));
    let interrupt = AtomicBool::new(false);

    assert!(stream.push_packet(Packet::new(1024), &cancel, &interrupt, None, None));
    assert!(stream.push_packet(Packet::new(1024), &cancel, &interrupt, None, None));
    let used_before = stream.inner.lock().unwrap().used_bytes;
    assert!(used_before >= 2048);

    // 先頭が Packet の間は消費せず、clear + Seek 投入で即座に Seek を受け取る
    let stream_waiter = Arc::clone(&stream);
    let cancel_waiter = Arc::clone(&cancel);
    let (done_tx, done_rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let ev = stream_waiter.pop_control_or_wait(&cancel_waiter);
        let _ = done_tx.send(ev);
    });
    assert!(
        done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
        "先頭が Packet の間は pop_control_or_wait がパケットを消費してはならない"
    );
    assert_eq!(
        stream.inner.lock().unwrap().used_bytes,
        used_before,
        "待機中にパケットメモリ予算が解放されてはならない"
    );

    stream.clear();
    stream.push_control(DemuxEvent::Seek {
        target_seconds: 15.0,
        generation: 2,
        cache_leading_frames: false,
    });
    let received = done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Seek 制御イベントで起床すること");
    assert!(matches!(
        received,
        Some(DemuxEvent::Seek {
            target_seconds,
            generation: 2,
            ..
        }) if (target_seconds - 15.0).abs() < 1e-6
    ));
    let _ = waiter.join();

    // close() で即 None を返す
    assert!(stream.push_packet(Packet::new(512), &cancel, &interrupt, None, None));
    let stream_close = Arc::clone(&stream);
    let cancel_close = Arc::clone(&cancel);
    let closer = thread::spawn(move || stream_close.pop_control_or_wait(&cancel_close));
    stream.close();
    assert!(closer.join().unwrap().is_none());
}

#[test]
fn i474_r1_02_failed_seek_after_backoff_interrupt_clears_needs_reopen_without_duplicate_error() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    let clip = TempTestFile::new("flv");
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64:r=10:d=3.0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=3.0",
            "-c:v",
            "flv1",
            "-c:a",
            "aac",
        ])
        .arg(clip.path())
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "テスト用 flv クリップ生成に失敗");
    let payload = std::fs::read(clip.path()).expect("read clip");
    let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (retry_hit_tx, retry_hit_rx) = mpsc::channel::<usize>();
    let hits_srv = Arc::clone(&hits);
    let stop_srv = Arc::clone(&stop);
    let payload_srv = payload.clone();
    let server = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_srv.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = stream else {
                break;
            };
            let mut buf = [0u8; 2048];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut buf);
            let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
            if hit == 0 {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload_srv[..cut_at]);
                let _ = stream.flush();
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                let _ = retry_hit_tx.send(hit);
            }
        }
    });

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    lavf.insert("seekable".to_string(), "0".to_string());
    let input = MediaInput::remote(format!("http://{addr}/stream.flv"), BTreeMap::new(), lavf);
    let opened = SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
        .expect("open remote stream");
    let video = opened.demuxer.video_stream().expect("video stream");
    let audio = opened.demuxer.audio_stream().expect("audio stream");
    let audio_errors = Arc::new(AtomicUsize::new(0));
    let audio_errors_bg = Arc::clone(&audio_errors);
    let drain_video = thread::spawn(move || while video.pop().is_some() {});
    let drain_audio = thread::spawn(move || {
        while let Some(ev) = audio.pop() {
            if matches!(ev, DemuxEvent::Error(_)) {
                audio_errors_bg.fetch_add(1, Ordering::AcqRel);
            }
        }
    });

    // 2 回目の 503（250ms 後の試行）到達を待ち、750ms バックオフ中に seek() を発行する
    assert_eq!(retry_hit_rx.recv_timeout(Duration::from_secs(3)), Ok(1));
    assert_eq!(retry_hit_rx.recv_timeout(Duration::from_secs(3)), Ok(2));

    // seekable=0 の FLV では perform_seek が失敗し、続く reopen_input も 503 で失敗して Seek 失敗分岐へ到達する。
    let seek_err = opened.demuxer.seek(2.5);
    assert!(seek_err.is_err(), "503 継続中の seek() はエラーになること");
    let hits_after_seek = hits.load(Ordering::Acquire);

    // VOD に対する jump_to_live を同期バリアとして使い、demux スレッドの次周回完了を確定させる
    assert!(opened.demuxer.jump_to_live(1, 0.0).is_err());
    assert_eq!(
        hits.load(Ordering::Acquire),
        hits_after_seek,
        "Seek 失敗後に needs_reopen が残留して旧位置へ追加 HTTP 再接続してはならない"
    );

    // `stop()` はキュー内の未読イベントを drain して破棄するため、
    // 先に drain_audio スレッドが Seek 失敗の DemuxEvent::Error を受領完了するのを待つ。
    let error_deadline = Instant::now() + Duration::from_secs(2);
    while audio_errors.load(Ordering::Acquire) == 0 && Instant::now() < error_deadline {
        thread::yield_now();
    }
    opened.demuxer.stop();
    let _ = drain_video.join();
    let _ = drain_audio.join();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert_eq!(
        audio_errors.load(Ordering::Acquire),
        1,
        "Seek 失敗時の DemuxEvent::Error が二重送出されてはならない"
    );
}

#[test]
fn i482_dmx_01_is_premature_remote_eof_boundaries() {
    // ローカル入力・ライブ・短尺・非有限値は対象外
    assert!(!is_premature_remote_eof(false, false, 60.0, 10.0));
    assert!(!is_premature_remote_eof(true, true, 60.0, 10.0));
    assert!(!is_premature_remote_eof(true, false, 5.0, 1.0));
    assert!(!is_premature_remote_eof(true, false, 4.9, 0.0));
    assert!(!is_premature_remote_eof(true, false, f64::NAN, 1.0));
    assert!(!is_premature_remote_eof(true, false, f64::INFINITY, 1.0));
    assert!(!is_premature_remote_eof(true, false, 60.0, f64::NAN));
    // duration - 3.0s 境界の前後
    assert!(is_premature_remote_eof(true, false, 10.0, 6.99));
    assert!(!is_premature_remote_eof(true, false, 10.0, 7.0));
    assert!(!is_premature_remote_eof(true, false, 10.0, 9.5));
    assert!(is_premature_remote_eof(true, false, 5.1, 2.0));
    assert!(!is_premature_remote_eof(true, false, 5.1, 2.1));
}

fn generate_short_audio_in_long_container_clip(
    path: &Path,
    video_duration: f64,
    audio_duration: f64,
) {
    let v_dur = format!("{video_duration:.2}");
    let a_dur = format!("{audio_duration:.2}");
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=blue:s=64x64:r=10:d={v_dur}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=44100:duration={a_dur}"),
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv420p",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg を実行できること");
    assert!(
        status.success(),
        "短尺音声入りテストクリップ生成に失敗しました"
    );
}

fn read_http_request_for_test(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;

    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while request.len() < 16_384 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|part| part == b"\r\n\r\n") {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn finish_http_stream_for_test(stream: &mut std::net::TcpStream) {
    use std::io::{Read, Write};
    use std::net::Shutdown;

    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn write_mkv_range_response_for_test(stream: &mut std::net::TcpStream, req: &str, payload: &[u8]) {
    use std::io::Write;

    let start = req
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            let rest = lower.strip_prefix("range: bytes=")?;
            rest.split('-').next()?.parse::<usize>().ok()
        })
        .unwrap_or(0)
        .min(payload.len());
    let slice = &payload[start..];
    let header = if start > 0 {
        format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            start,
            payload.len().saturating_sub(1),
            payload.len(),
            slice.len()
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            slice.len()
        )
    };
    if stream.write_all(header.as_bytes()).is_ok() {
        let _ = stream.write_all(slice);
    }
    finish_http_stream_for_test(stream);
}

fn spawn_loopback_http_server_for_test<F>(
    handler: F,
) -> (
    std::net::SocketAddr,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<AtomicBool>,
    JoinHandle<()>,
)
where
    F: Fn(usize, &str, &mut std::net::TcpStream) + Send + Sync + 'static,
{
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_srv = Arc::clone(&hits);
    let stop_srv = Arc::clone(&stop);
    let handler = Arc::new(handler);
    let server = thread::spawn(move || {
        let mut workers = Vec::new();
        for stream in listener.incoming() {
            if stop_srv.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = stream else {
                break;
            };
            let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
            let handler = Arc::clone(&handler);
            workers.push(thread::spawn(move || {
                let req = read_http_request_for_test(&mut stream);
                handler(hit, &req, &mut stream);
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    (addr, hits, stop, server)
}

#[test]
fn i482_dmx_02_remote_premature_eof_reconnects_and_completes_stream() {
    use std::io::Write;

    let clip = TempTestFile::new("mkv");
    generate_long_av_clip(clip.path(), 8.0);
    let payload = Arc::new(std::fs::read(clip.path()).expect("read clip"));
    let cut_at = (payload.len() / 3).max(8192).min(payload.len() - 1);

    let payload_srv = Arc::clone(&payload);
    let (addr, hits, stop, server) = spawn_loopback_http_server_for_test(
        move |hit, req, stream| {
            if hit == 0 {
                // Content-Length を省いて途中バイトで正常 TCP FIN を返し、
                // FFmpeg に premature EOF (AVERROR_EOF) を返させる。
                let header =
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).is_ok() {
                    let _ = stream.write_all(&payload_srv[..cut_at]);
                }
                finish_http_stream_for_test(stream);
            } else {
                write_mkv_range_response_for_test(stream, req, &payload_srv);
            }
        },
    );

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
    let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, true, true)
        .expect("open remote stream");
    assert!(
        opened.duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS,
        "テストクリップ尺が 5 秒超であること: {}",
        opened.duration_seconds
    );
    let video = opened.demuxer.video_stream().expect("video stream");
    let audio = opened.demuxer.audio_stream().expect("audio stream");
    let audio_join = thread::spawn(move || {
        let mut audio_errors = Vec::new();
        while let Some(ev) = audio.pop() {
            match ev {
                DemuxEvent::Eof => break,
                DemuxEvent::Error(err) => {
                    audio_errors.push(err);
                    break;
                }
                _ => {}
            }
        }
        audio_errors
    });

    let mut saw_reconnect = false;
    let mut saw_eof = false;
    let mut packets_after_reconnect = 0usize;
    let mut max_pts_seconds = 0.0_f64;
    let v_tb = opened.video.expect("video info").time_base;
    loop {
        match video.pop() {
            Some(DemuxEvent::Packet(pkt)) => {
                if let Some(pts) = pkt.pts() {
                    max_pts_seconds = max_pts_seconds.max(pts as f64 * f64::from(v_tb));
                }
                if saw_reconnect {
                    packets_after_reconnect += 1;
                }
            }
            Some(DemuxEvent::Reconnect { .. }) => saw_reconnect = true,
            Some(DemuxEvent::Eof) => {
                saw_eof = true;
                break;
            }
            Some(DemuxEvent::Error(err)) => {
                panic!("premature EOF 後の再接続でエラー終了した: {err}");
            }
            Some(_) => {}
            None => break,
        }
    }
    opened.demuxer.stop();
    let audio_errors = audio_join.join().expect("audio drain join");
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert!(
        audio_errors.is_empty(),
        "音声側エラーなし: {audio_errors:?}"
    );
    assert!(saw_reconnect, "premature EOF で Reconnect が発行されること");
    assert!(saw_eof, "再接続後に真の EOF まで完走すること");
    assert!(
        packets_after_reconnect > 0,
        "再接続後に後半パケットを読み切ること"
    );
    assert!(
        max_pts_seconds >= opened.duration_seconds - PREMATURE_EOF_MARGIN_SECONDS,
        "終端付近まで読み切ること: max_pts={max_pts_seconds}, duration={}",
        opened.duration_seconds
    );
    assert!(hits.load(Ordering::Acquire) >= 2);
}

#[test]
fn i482_dmx_03_short_track_recheck_confirms_true_eof_without_error() {
    // コンテナ尺 8.0s に対し音声トラック実データが 2.5s で終わる短尺トラックを模す
    let clip = TempTestFile::new("mkv");
    generate_short_audio_in_long_container_clip(clip.path(), 8.0, 2.5);
    let payload = Arc::new(std::fs::read(clip.path()).expect("read short-audio clip"));

    let payload_srv = Arc::clone(&payload);
    let (addr, hits, stop, server) =
        spawn_loopback_http_server_for_test(move |_hit, req, stream| {
            write_mkv_range_response_for_test(stream, req, &payload_srv);
        });

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    let input = MediaInput::remote(format!("http://{addr}/short.mkv"), BTreeMap::new(), lavf);
    // 音声ストリームのみ選択して開く（コンテナ尺 8s に対し音声は 2.5s で終わる）
    let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, false, true)
        .expect("open short audio stream");
    assert!(opened.duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS);
    let audio = opened.demuxer.audio_stream().expect("audio stream");
    let mut saw_reconnect = false;
    let mut saw_eof = false;
    loop {
        match audio.pop() {
            Some(DemuxEvent::Reconnect { .. }) => saw_reconnect = true,
            Some(DemuxEvent::Eof) => {
                saw_eof = true;
                break;
            }
            Some(DemuxEvent::Error(err)) => {
                panic!("真の短尺トラックがエラー終了してはならない: {err}");
            }
            Some(_) => {}
            None => break,
        }
    }
    opened.demuxer.stop();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert!(
        saw_reconnect,
        "1 回目の途中 EOF で再確認再接続が行われること"
    );
    assert!(
        saw_eof,
        "再確認後に真の短尺終端として正常 EOF が確定すること"
    );
    // 再確認 1 回で終了し、エピソード上限まで無駄な再接続を繰り返さないこと
    assert!(
        hits.load(Ordering::Acquire) <= 4,
        "過剰な再接続ループが起きていないこと: hits={}",
        hits.load(Ordering::Acquire)
    );
}

#[test]
fn i482_dmx_04_premature_eof_reopen_403_promotes_immediately_to_error() {
    use std::io::Write;

    let clip = TempTestFile::new("mkv");
    generate_long_av_clip(clip.path(), 8.0);
    let payload = Arc::new(std::fs::read(clip.path()).expect("read clip"));
    let cut_at = (payload.len() / 3).max(8192).min(payload.len() - 1);

    let payload_srv = Arc::clone(&payload);
    let (addr, hits, stop, server) = spawn_loopback_http_server_for_test(
        move |hit, _req, stream| {
            if hit == 0 {
                let header =
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).is_ok() {
                    let _ = stream.write_all(&payload_srv[..cut_at]);
                }
                finish_http_stream_for_test(stream);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                finish_http_stream_for_test(stream);
            }
        },
    );

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
    let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, true, true)
        .expect("open remote stream");
    let video = opened.demuxer.video_stream().expect("video stream");
    let audio = opened.demuxer.audio_stream().expect("audio stream");
    let audio_join = thread::spawn(move || {
        while let Some(ev) = audio.pop() {
            if matches!(ev, DemuxEvent::Eof | DemuxEvent::Error(_)) {
                break;
            }
        }
    });

    let mut observed_error = None;
    loop {
        match video.pop() {
            Some(DemuxEvent::Error(err)) => {
                observed_error = Some(err);
                break;
            }
            Some(DemuxEvent::Eof) => {
                panic!("403 再オープン失敗が正常 EOF として握りつぶされてはならない");
            }
            Some(_) => {}
            None => break,
        }
    }
    opened.demuxer.stop();
    let _ = audio_join.join();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    let err = observed_error.expect("403 が DemuxEvent::Error へ昇格すること");
    assert!(
        err.to_ascii_lowercase().contains("403") || err.to_ascii_lowercase().contains("forbidden"),
        "403 診断が含まれること: {err}"
    );
    assert_eq!(
        hits.load(Ordering::Acquire),
        2,
        "初回 + 403 の 2 回で即打ち切りすること"
    );
}

#[test]
fn i482_dmx_05_muxed_short_audio_track_confirms_eof_without_spurious_reconnect() {
    // 複合コンテナ（映像 8.0s + 音声 2.5s）を映像・音声の両方で開いたとき、
    // 映像がコンテナ終端まで読めていれば音声短尺で premature EOF を誤検出し
    // 不要な HTTP 再接続を起こさないこと。
    let clip = TempTestFile::new("mkv");
    generate_short_audio_in_long_container_clip(clip.path(), 8.0, 2.5);
    let payload = Arc::new(std::fs::read(clip.path()).expect("read muxed short-audio clip"));

    let payload_srv = Arc::clone(&payload);
    let (addr, hits, stop, server) =
        spawn_loopback_http_server_for_test(move |_hit, req, stream| {
            write_mkv_range_response_for_test(stream, req, &payload_srv);
        });

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    let input = MediaInput::remote(
        format!("http://{addr}/muxed_short_audio.mkv"),
        BTreeMap::new(),
        lavf,
    );
    let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, true, true)
        .expect("open muxed stream");
    assert!(opened.duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS);
    let video = opened.demuxer.video_stream().expect("video stream");
    let audio = opened.demuxer.audio_stream().expect("audio stream");
    let audio_join = thread::spawn(move || {
        let mut reconnects = 0usize;
        let mut saw_eof = false;
        let mut errors = Vec::new();
        while let Some(ev) = audio.pop() {
            match ev {
                DemuxEvent::Reconnect { .. } => reconnects += 1,
                DemuxEvent::Eof => {
                    saw_eof = true;
                    break;
                }
                DemuxEvent::Error(err) => {
                    errors.push(err);
                    break;
                }
                _ => {}
            }
        }
        (reconnects, saw_eof, errors)
    });

    let mut video_reconnects = 0usize;
    let mut video_eof = false;
    while let Some(ev) = video.pop() {
        match ev {
            DemuxEvent::Reconnect { .. } => video_reconnects += 1,
            DemuxEvent::Eof => {
                video_eof = true;
                break;
            }
            DemuxEvent::Error(err) => {
                panic!("複合コンテナの正常終端でエラー終了してはならない: {err}");
            }
            _ => {}
        }
    }
    let (audio_reconnects, audio_eof, audio_errors) = audio_join.join().expect("audio join");
    opened.demuxer.stop();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert!(video_eof, "映像側が正常 EOF に到達すること");
    assert!(audio_eof, "音声側が正常 EOF に到達すること");
    assert!(
        audio_errors.is_empty(),
        "音声側エラーなし: {audio_errors:?}"
    );
    assert_eq!(
        video_reconnects, 0,
        "映像が終端まで読めている複合コンテナで不要な Reconnect が起きないこと"
    );
    assert_eq!(
        audio_reconnects, 0,
        "音声側にも不要な Reconnect が起きないこと"
    );
    assert_eq!(
        hits.load(Ordering::Acquire),
        1,
        "不要な HTTP 再オープンが走らず 1 リクエストで完走すること"
    );
}

#[test]
fn i482_dmx_06_premature_eof_recheck_blocks_progress_reset_for_pts_less_and_asymmetric_mux() {
    // (a) PTS なし入力で再接続後に 64 パケット超を読んでも premature_eof_recheck_pending と
    //     episodes が消去されず無限再接続にならないこと。
    let mut tracker = ReconnectTracker::default();
    assert!(tracker.begin_episode(None, 0.0).is_some());
    tracker.begin_premature_eof_recheck(0.0);
    for _ in 0..(RECONNECT_PROGRESS_RESET_PACKETS + 20) {
        tracker.note_premature_eof_recheck_progress(None);
        assert!(
            !tracker.note_packet_progress(false, None),
            "premature_eof_recheck_pending 中は PTS なし 64 パケット超で回復リセットしてはならない"
        );
    }
    assert!(tracker.premature_eof_recheck_pending);
    assert_eq!(tracker.episodes, 1);

    // (b) 複合コンテナで音声 0.2s・映像 3.0s の非対称短尺終端後、再接続シークで
    //     映像のみ 2.5s (>= 0.2 + 2.0 だが 3.0 + 0.05 未満) が届いても
    //     premature_eof_recheck_pending が消去されないこと。
    let mut mux = ReconnectTracker::default();
    assert_eq!(mux.begin_episode(Some(0.2), 0.2), Some(0.2));
    mux.begin_premature_eof_recheck(3.0);
    mux.note_premature_eof_recheck_progress(Some(2.5));
    assert!(
        !mux.note_packet_progress(false, Some(2.5)),
        "前回 max PTS (3.0s) を超える前に episodes や recheck フラグを消してはならない"
    );
    assert!(mux.premature_eof_recheck_pending);
    assert_eq!(mux.episodes, 1);

    // 真に前回 EOF 位置 (3.0 + 0.05s) を超えた後は recheck が解除され、通常どおり回復リセット可能
    mux.note_premature_eof_recheck_progress(Some(3.2));
    assert!(!mux.premature_eof_recheck_pending);
    assert!(mux.note_packet_progress(false, Some(3.2)));
    assert_eq!(mux.episodes, 0);
}

#[test]
fn player_opt_01_seek_stop_pause_resume_close_1000_stress_no_hang() {
    let dir = tempfile::tempdir().expect("tempdir 作成");
    let clip_path = dir.path().join("stress_seek_stop.mp4");
    generate_av_clip(&clip_path);
    let input = MediaInput::local(&clip_path);

    // 1) 実 SharedPacketDemuxer 上で 1,000 回の seek / pause / resume / stop 連打を検証する。
    //    小さな共有メモリ上限 (4 KiB) を与えて acquire / wait_stream_budget / pop / EOF 待機を網羅する。
    let (done_tx, done_rx) = mpsc::channel();
    let stress_input = input.clone();
    let stress_thread = thread::spawn(move || {
        let mut total_ops = 0_usize;
        for cycle in 0..10_usize {
            let opened = SharedPacketDemuxer::open_with_selection(
                stress_input.clone(),
                None,
                4 * 1024,
                true,
                true,
            )
            .expect("demuxer open に成功すること");
            let demuxer = opened.demuxer;
            let video_stream = demuxer.video_stream().expect("video stream");
            let audio_stream = demuxer.audio_stream().expect("audio stream");
            let paused = Arc::new(AtomicBool::new(false));
            let stop_consumers = Arc::new(AtomicBool::new(false));

            let spawn_consumer = |stream: Arc<DemuxPacketStream>,
                                  paused_flag: Arc<AtomicBool>,
                                  stop_flag: Arc<AtomicBool>| {
                thread::spawn(move || {
                    while !stop_flag.load(Ordering::Acquire) {
                        if paused_flag.load(Ordering::Acquire) {
                            thread::yield_now();
                            continue;
                        }
                        if stream.pop().is_none() {
                            break;
                        }
                    }
                })
            };
            let v_consumer = spawn_consumer(
                Arc::clone(&video_stream),
                Arc::clone(&paused),
                Arc::clone(&stop_consumers),
            );
            let a_consumer = spawn_consumer(
                Arc::clone(&audio_stream),
                Arc::clone(&paused),
                Arc::clone(&stop_consumers),
            );

            for step in 0..100_usize {
                // pause / resume を交互に切り替え、満杯ブロック状態と消費状態の両方から seek する。
                paused.store(step % 3 == 0, Ordering::Release);
                let target = ((step % 5) as f64) * 0.1;
                demuxer
                    .seek(target)
                    .unwrap_or_else(|e| panic!("cycle={cycle} step={step} seek 失敗: {e}"));
                total_ops += 1;
            }
            // 偶数サイクルは一時停止（満杯待機）のまま、奇数サイクルは消費再開後に stop() する。
            paused.store(cycle % 2 == 0, Ordering::Release);
            stop_consumers.store(true, Ordering::Release);
            demuxer.stop();
            v_consumer.join().expect("video consumer join");
            a_consumer.join().expect("audio consumer join");
        }
        let _ = done_tx.send(total_ops);
    });

    let completed_seeks = done_rx
        .recv_timeout(Duration::from_secs(45))
        .expect("1,000 回 seek/pause/resume/stop ストレスでハングが発生してはならない");
    stress_thread.join().expect("stress thread panicked");
    assert_eq!(completed_seeks, 1_000);

    // 2) DemuxPacketStream::pop / pop_control_or_wait / wait_stream_budget / SharedPacketMemory::acquire の
    //    1,000 回並行 close / wake / seek 連打で Lost-Wakeup ハング 0 件を確認する。
    for round in 0..1_000_usize {
        let mem = Arc::new(SharedPacketMemory::new(2048));
        let stream = Arc::new(DemuxPacketStream::new(Arc::clone(&mem), Some(2048)));
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(AtomicBool::new(false));
        assert!(stream.push_packet(Packet::new(1500), &cancel, &interrupt, None, None));

        let p_stream = Arc::clone(&stream);
        let p_cancel = Arc::clone(&cancel);
        let p_interrupt = Arc::clone(&interrupt);
        let (prod_tx, prod_rx) = mpsc::channel();
        let producer = thread::spawn(move || {
            let _ = p_stream.push_packet(Packet::new(1500), &p_cancel, &p_interrupt, None, None);
            let _ = prod_tx.send(());
        });

        let c_stream = Arc::clone(&stream);
        let c_cancel = Arc::clone(&cancel);
        let (cons_tx, cons_rx) = mpsc::channel();
        let consumer = thread::spawn(move || {
            if round % 2 == 0 {
                let _ = c_stream.pop_control_or_wait(&c_cancel);
            } else {
                // Packet を消費しつつ空待機に入り、Seek または close での起床を検証する
                while let Some(ev) = c_stream.pop() {
                    if matches!(ev, DemuxEvent::Seek { .. }) {
                        break;
                    }
                }
            }
            let _ = cons_tx.send(());
        });

        if round % 3 == 0 {
            // 本番 `run_demux_thread` は単一スレッドで `push_packet` 中断後に
            // `clear()` → `push_control(Seek)` を直列実行するため、先に producer を中断・完了させる。
            interrupt.store(true, Ordering::SeqCst);
            mem.wake();
            stream.wake();
            if prod_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                cancel.store(true, Ordering::Release);
                mem.wake();
                stream.close();
                let _ = producer.join();
                let _ = consumer.join();
                panic!("round={round} producer がハング");
            }
            stream.clear();
            stream.push_control(DemuxEvent::Seek {
                target_seconds: 1.0,
                generation: round as u64 + 1,
                cache_leading_frames: false,
            });
        } else {
            cancel.store(true, Ordering::Release);
            mem.wake();
            stream.close();
            if prod_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                mem.wake();
                stream.close();
                let _ = producer.join();
                let _ = consumer.join();
                panic!("round={round} producer がハング");
            }
        }

        if cons_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            cancel.store(true, Ordering::Release);
            mem.wake();
            stream.close();
            let _ = producer.join();
            let _ = consumer.join();
            panic!("round={round} consumer がハング");
        }
        producer.join().unwrap();
        consumer.join().unwrap();
    }
}

#[test]
fn player_opt_01_clear_interrupt_if_no_pending_preserves_interrupt_when_control_pending() {
    let interrupt = AtomicBool::new(true);
    let pending_controls = AtomicUsize::new(1);

    // pending_controls > 0 の間は interrupt を消さず false を返す（再接続・連続シーク割り込み保護）
    assert!(!clear_interrupt_if_no_pending(
        &interrupt,
        &pending_controls
    ));
    assert!(interrupt.load(Ordering::Acquire));

    // pending_controls == 0 になれば安全に interrupt を解除して true を返す
    pending_controls.store(0, Ordering::SeqCst);
    assert!(clear_interrupt_if_no_pending(&interrupt, &pending_controls));
    assert!(!interrupt.load(Ordering::Acquire));
}

fn build_i512_reconnect_test_state(
    input: MediaInput,
) -> (DemuxThreadState, Arc<DemuxPacketStream>) {
    let memory = Arc::new(SharedPacketMemory::new(64 * 1024));
    let video_stream = Arc::new(DemuxPacketStream::new(memory, None));
    let state = DemuxThreadState {
        input,
        cancel: Arc::new(AtomicBool::new(false)),
        interrupt: Arc::new(AtomicBool::new(false)),
        pending_controls: Arc::new(AtomicUsize::new(0)),
        generation: Arc::new(AtomicU64::new(0)),
        video_stream: Some((0, Arc::clone(&video_stream))),
        audio_stream: None,
        origin_seconds: 0.0,
        duration_seconds: 0.2,
        is_live: false,
        forward_capacity_bytes: 64 * 1024,
        video_time_base: None,
        audio_time_base: None,
        last_seek_target_seconds: Mutex::new(0.0),
        stream_positions: Mutex::new((None, None)),
        reconnect_signal: None,
        after_reopen_for_reconnect_hook: None,
        after_reopen_for_seek_hook: None,
        control_wait_hook: None,
    };
    (state, video_stream)
}

#[test]
fn i512_attempt_reconnect_episode_preserves_interrupt_and_returns_interrupted_on_pending_controls()
{
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let local_input = MediaInput::local(clip.path());

    // ケース 1: cancel=false, interrupt=false, pending_controls=1 のとき
    // reopen 成功後の 2 段ガードで clear_interrupt_if_no_pending が false を返し、
    // Reconnect を配信せず Interrupted を返すこと。
    let (state, video_stream) = build_i512_reconnect_test_state(local_input.clone());
    state.pending_controls.store(1, Ordering::SeqCst);
    let mut ictx = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期ローカルオープンに成功すること");
    let outcome = attempt_reconnect_episode(&mut ictx, &state, "simulated eof", 0.0, 1);
    assert_eq!(outcome, ReconnectEpisodeOutcome::Interrupted);
    assert!(
        video_stream
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "pending_controls > 0 のとき DemuxEvent::Reconnect を配信してはならない"
    );

    // ケース 2: reopen_input_for_reconnect が Ok(reopened) を返す直前に
    // pending_controls.fetch_add(1, SeqCst) と interrupt.store(true, SeqCst) が競合注入された場合、
    // Ok(mut reopened) 分岐の 2 段ガードへ確定到達して Interrupted を返し、
    // interrupt == true を保持したまま Reconnect を配信しないこと。
    let (mut post_reopen_state, post_reopen_video_stream) =
        build_i512_reconnect_test_state(local_input.clone());
    let post_reopen_hook_fired = Arc::new(AtomicBool::new(false));
    let post_reopen_hook_fired_clone = Arc::clone(&post_reopen_hook_fired);
    post_reopen_state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
        st.pending_controls.fetch_add(1, Ordering::SeqCst);
        st.interrupt.store(true, Ordering::SeqCst);
        post_reopen_hook_fired_clone.store(true, Ordering::Release);
    }));
    let mut post_reopen_ictx = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期ローカルオープンに成功すること");
    let post_reopen_outcome = attempt_reconnect_episode(
        &mut post_reopen_ictx,
        &post_reopen_state,
        "simulated eof",
        0.0,
        1,
    );
    assert!(
        post_reopen_hook_fired.load(Ordering::Acquire),
        "Ok(reopened) 直前フックが発火していること"
    );
    assert_eq!(post_reopen_outcome, ReconnectEpisodeOutcome::Interrupted);
    assert!(
        post_reopen_state.interrupt.load(Ordering::Acquire),
        "Ok(mut reopened) 競合割り込み後に interrupt == true が保持されること"
    );
    assert!(
        post_reopen_video_stream
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "Ok(mut reopened) 競合割り込み時に DemuxEvent::Reconnect を配信してはならない"
    );

    // ケース 3: reopen_input_for_reconnect 実行中（HTTP 200 応答送出前）の AVIOInterruptCB 中断検証。
    // 別スレッドから pending_controls.fetch_add(1, SeqCst) と interrupt.store(true, SeqCst) を投入したとき、
    // Err(reopen_failure) 分岐経由でも Interrupted を返し interrupt == true を保持したまま
    // Reconnect を配信しないこと。
    let payload = std::fs::read(clip.path()).expect("read clip");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let stop_server = Arc::new(AtomicBool::new(false));
    let (req_seen_tx, req_seen_rx) = mpsc::channel::<()>();
    let (injected_tx, injected_rx) = mpsc::channel::<()>();

    let remote_input = MediaInput::remote(
        format!("http://{addr}/clip.mkv"),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let (http_state, http_video_stream) = build_i512_reconnect_test_state(remote_input);
    let injector_pending = Arc::clone(&http_state.pending_controls);
    let injector_interrupt = Arc::clone(&http_state.interrupt);
    let injector_join = thread::spawn(move || {
        if req_seen_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            injector_pending.fetch_add(1, Ordering::SeqCst);
            injector_interrupt.store(true, Ordering::SeqCst);
            let _ = injected_tx.send(());
            return true;
        }
        false
    });

    let stop_clone = Arc::clone(&stop_server);
    let server_join = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            if stop_clone.load(Ordering::Acquire) {
                return;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            let _ = req_seen_tx.send(());
            let _ = injected_rx.recv_timeout(Duration::from_secs(5));
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&payload);
            let _ = stream.flush();
        }
    });

    let mut http_ictx = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期オープンに成功すること");
    let http_outcome =
        attempt_reconnect_episode(&mut http_ictx, &http_state, "simulated http eof", 0.0, 1);

    stop_server.store(true, Ordering::Release);
    let _ = TcpStream::connect(addr);
    server_join.join().expect("server thread join");
    assert!(
        injector_join.join().expect("injector thread join"),
        "HTTP サーバ受信後に pending_controls/interrupt 競合注入が発火していること"
    );

    assert_eq!(http_outcome, ReconnectEpisodeOutcome::Interrupted);
    assert!(
        http_state.interrupt.load(Ordering::Acquire),
        "競合割り込み後に interrupt == true が保持されること"
    );
    assert!(
        http_video_stream
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "競合割り込み時に DemuxEvent::Reconnect を配信してはならない"
    );
}

#[test]
fn i512_attempt_reconnect_episode_respects_standalone_interrupt_and_succeeds_when_clear() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let local_input = MediaInput::local(clip.path());

    // ケース 1: pending_controls=0, interrupt=true, cancel=false（事前設定時）
    // wait_reconnect_backoff で単独 interrupt を検知し、true のまま Interrupted を返すこと。
    let (state_interrupted, video_interrupted) =
        build_i512_reconnect_test_state(local_input.clone());
    state_interrupted.interrupt.store(true, Ordering::SeqCst);
    let mut ictx_interrupted = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期オープンに成功すること");
    let outcome_interrupted = attempt_reconnect_episode(
        &mut ictx_interrupted,
        &state_interrupted,
        "simulated eof",
        0.0,
        1,
    );
    assert_eq!(outcome_interrupted, ReconnectEpisodeOutcome::Interrupted);
    assert!(
        state_interrupted.interrupt.load(Ordering::Acquire),
        "単独 interrupt は解除されず true のまま維持されること"
    );
    assert!(
        video_interrupted
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "単独 interrupt 時に DemuxEvent::Reconnect を配信してはならない"
    );

    // ケース 2: reopen_input_for_reconnect が Ok(reopened) を返す直前に
    // pending_controls=0 のまま単独 interrupt=true が投入された場合、
    // Ok(mut reopened) 分岐の 2 段ガード前段（state.interrupt.load(Ordering::Acquire)）へ確定到達し、
    // Interrupted を返して interrupt == true を維持すること（単純置換退行防止）。
    let (mut post_reopen_state, post_reopen_video) =
        build_i512_reconnect_test_state(local_input.clone());
    let post_reopen_hook_fired = Arc::new(AtomicBool::new(false));
    let post_reopen_hook_fired_clone = Arc::clone(&post_reopen_hook_fired);
    post_reopen_state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
        st.interrupt.store(true, Ordering::SeqCst);
        post_reopen_hook_fired_clone.store(true, Ordering::Release);
    }));
    let mut post_reopen_ictx = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期オープンに成功すること");
    let post_reopen_outcome = attempt_reconnect_episode(
        &mut post_reopen_ictx,
        &post_reopen_state,
        "simulated eof",
        0.0,
        1,
    );
    assert!(
        post_reopen_hook_fired.load(Ordering::Acquire),
        "Ok(reopened) 直前フックが発火していること"
    );
    assert_eq!(post_reopen_outcome, ReconnectEpisodeOutcome::Interrupted);
    assert!(
        post_reopen_state.interrupt.load(Ordering::Acquire),
        "Ok(mut reopened) 分岐の単独 interrupt が解除されず true のまま維持されること"
    );
    assert!(
        post_reopen_video
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "Ok(mut reopened) 分岐の単独 interrupt 時に DemuxEvent::Reconnect を配信してはならない"
    );

    // ケース 3: reopen_input_for_reconnect 実行中（HTTP 200 応答送出前）の AVIOInterruptCB 中断検証。
    // pending_controls=0 のまま単独 interrupt=true が投入された場合、
    // Err(reopen_failure) 分岐経由でも Interrupted を返し interrupt == true を維持すること。
    let payload = std::fs::read(clip.path()).expect("read clip");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let stop_server = Arc::new(AtomicBool::new(false));
    let (req_seen_tx, req_seen_rx) = mpsc::channel::<()>();
    let (injected_tx, injected_rx) = mpsc::channel::<()>();

    let remote_input = MediaInput::remote(
        format!("http://{addr}/standalone-interrupt.mkv"),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let (http_state, http_video_stream) = build_i512_reconnect_test_state(remote_input);
    let injector_interrupt = Arc::clone(&http_state.interrupt);
    let injector_join = thread::spawn(move || {
        if req_seen_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            injector_interrupt.store(true, Ordering::SeqCst);
            let _ = injected_tx.send(());
            return true;
        }
        false
    });

    let stop_clone = Arc::clone(&stop_server);
    let server_join = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            if stop_clone.load(Ordering::Acquire) {
                return;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            let _ = req_seen_tx.send(());
            let _ = injected_rx.recv_timeout(Duration::from_secs(5));
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&payload);
            let _ = stream.flush();
        }
    });

    let mut http_ictx = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期オープンに成功すること");
    let http_outcome =
        attempt_reconnect_episode(&mut http_ictx, &http_state, "simulated http eof", 0.0, 1);

    stop_server.store(true, Ordering::Release);
    let _ = TcpStream::connect(addr);
    server_join.join().expect("server thread join");
    assert!(
        injector_join.join().expect("injector thread join"),
        "HTTP サーバ受信後に単独 interrupt 注入が発火していること"
    );

    assert_eq!(http_outcome, ReconnectEpisodeOutcome::Interrupted);
    assert!(
        http_state.interrupt.load(Ordering::Acquire),
        "reopen 中の単独 interrupt も解除されず true のまま維持されること"
    );
    assert!(
        http_video_stream
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "reopen 中の単独 interrupt 時に DemuxEvent::Reconnect を配信してはならない"
    );

    // ケース 4: pending_controls=0, interrupt=false, cancel=false の正常再接続
    let (state_clear, video_clear) = build_i512_reconnect_test_state(local_input.clone());
    let mut ictx_clear = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("初期オープンに成功すること");
    let outcome_clear =
        attempt_reconnect_episode(&mut ictx_clear, &state_clear, "simulated eof", 0.0, 1);
    assert_eq!(outcome_clear, ReconnectEpisodeOutcome::Reconnected);
    assert!(
        !state_clear.interrupt.load(Ordering::Acquire),
        "正常再接続後は interrupt が false であること"
    );
    assert!(
        matches!(
            video_clear.pop(),
            Some(DemuxEvent::Reconnect {
                discard_before_seconds: Some(_)
            })
        ),
        "正常再接続時に DemuxEvent::Reconnect が配信されること"
    );
    assert!(
        video_clear
            .inner
            .lock()
            .expect("queue lock")
            .events
            .is_empty(),
        "正常再接続時の配信イベントは DemuxEvent::Reconnect 1 件のみであること"
    );
}

#[test]
fn demux_lock_01_is_empty_atomic_tracks_all_queue_transitions() {
    let memory = Arc::new(SharedPacketMemory::new(64 * 1024));
    let stream = Arc::new(DemuxPacketStream::new(memory, None));
    let cancel = AtomicBool::new(false);
    let interrupt = AtomicBool::new(false);

    // 初期状態
    assert!(stream.is_empty_atomic());
    assert!(stream.is_empty());

    // push_packet -> non-empty
    assert!(stream.push_packet(Packet::new(128), &cancel, &interrupt, None, None));
    assert!(!stream.is_empty_atomic());
    assert!(!stream.is_empty());

    // push_control で 2 件目を追加し、pop で 1 件消費しても non-empty のまま
    stream.push_control(DemuxEvent::Eof);
    assert!(!stream.is_empty_atomic());
    assert!(matches!(stream.pop(), Some(DemuxEvent::Packet(_))));
    assert!(!stream.is_empty_atomic());
    assert!(!stream.is_empty());

    // pop_control_or_wait で最後の制御イベントを消費すると empty に戻る
    assert!(matches!(
        stream.pop_control_or_wait(&cancel),
        Some(DemuxEvent::Eof)
    ));
    assert!(stream.is_empty_atomic());
    assert!(stream.is_empty());

    // push_control -> clear -> empty
    stream.push_control(DemuxEvent::Eof);
    assert!(!stream.is_empty_atomic());
    stream.clear();
    assert!(stream.is_empty_atomic());
    assert!(stream.is_empty());

    // push_packet -> pop (最後の 1 件) -> empty
    assert!(stream.push_packet(Packet::new(64), &cancel, &interrupt, None, None));
    assert!(!stream.is_empty_atomic());
    assert!(matches!(stream.pop(), Some(DemuxEvent::Packet(_))));
    assert!(stream.is_empty_atomic());
    assert!(stream.is_empty());

    // push_control -> close -> empty、close 後の push_packet 失敗でも empty 維持
    stream.push_control(DemuxEvent::Eof);
    assert!(!stream.is_empty_atomic());
    stream.close();
    assert!(stream.is_empty_atomic());
    assert!(stream.is_empty());
    assert!(!stream.push_packet(Packet::new(64), &cancel, &interrupt, None, None));
    assert!(stream.is_empty_atomic());
    assert!(stream.is_empty());
}

#[test]
fn demux_lock_02_wait_stream_budget_and_check_empty_preserves_budget_and_allow_empty() {
    let cancel = AtomicBool::new(false);
    let interrupt = AtomicBool::new(false);

    // サブ上限なし: 空/非空を単一ロックで正確に返す
    let unlimited = Arc::new(DemuxPacketStream::new(
        Arc::new(SharedPacketMemory::new(64 * 1024)),
        None,
    ));
    assert_eq!(
        unlimited.wait_stream_budget_and_check_empty(512, &cancel, &interrupt, false),
        Some(true)
    );
    assert!(unlimited.push_packet(Packet::new(128), &cancel, &interrupt, None, None));
    assert_eq!(
        unlimited.wait_stream_budget_and_check_empty(512, &cancel, &interrupt, false),
        Some(false)
    );

    // サブ上限あり: 空キューでは超過サイズでも最低 1 パケットを許可する
    let limited = Arc::new(DemuxPacketStream::new(
        Arc::new(SharedPacketMemory::new(64 * 1024)),
        Some(512),
    ));
    assert_eq!(
        limited.wait_stream_budget_and_check_empty(2048, &cancel, &interrupt, false),
        Some(true)
    );

    // 非空で上限超過時は ignore_stream_limit=true のみバイパスし Some(false) を返す
    assert!(limited.push_packet(Packet::new(200), &cancel, &interrupt, None, None));
    assert_eq!(
        limited.wait_stream_budget_and_check_empty(1024, &cancel, &interrupt, true),
        Some(false)
    );

    // ignore_stream_limit=false では interrupt で None が返る
    let interrupt_flag = AtomicBool::new(true);
    assert_eq!(
        limited.wait_stream_budget_and_check_empty(1024, &cancel, &interrupt_flag, false),
        None
    );

    // 待機スレッドは pop() で空きができた瞬間に解放され Some(true) を受け取る
    let wait_stream = Arc::clone(&limited);
    let wait_cancel = Arc::new(AtomicBool::new(false));
    let wait_interrupt = Arc::new(AtomicBool::new(false));
    let wc = Arc::clone(&wait_cancel);
    let wi = Arc::clone(&wait_interrupt);
    let handle = std::thread::spawn(move || {
        wait_stream.wait_stream_budget_and_check_empty(512, &wc, &wi, false)
    });
    assert!(
        limited.wait_until_stream_budget_blocked(1, &wait_cancel, Duration::from_secs(2)),
        "budget 超過時に待機状態へ入ること"
    );
    assert!(matches!(limited.pop(), Some(DemuxEvent::Packet(_))));
    assert_eq!(handle.join().expect("waiter join"), Some(true));
}

#[test]
fn demux_lock_03_local_positions_reset_on_seek_jump_and_reconnect() {
    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let local_input = MediaInput::local(clip.path());

    let memory = Arc::new(SharedPacketMemory::new(64 * 1024));
    let video_stream = Arc::new(DemuxPacketStream::new(Arc::clone(&memory), None));
    let audio_stream = Arc::new(DemuxPacketStream::new(memory, None));
    let mut state = DemuxThreadState {
        input: local_input.clone(),
        cancel: Arc::new(AtomicBool::new(false)),
        interrupt: Arc::new(AtomicBool::new(false)),
        pending_controls: Arc::new(AtomicUsize::new(0)),
        generation: Arc::new(AtomicU64::new(0)),
        video_stream: Some((0, Arc::clone(&video_stream))),
        audio_stream: Some((1, Arc::clone(&audio_stream))),
        origin_seconds: 1.0,
        duration_seconds: 10.0,
        is_live: false,
        forward_capacity_bytes: 64 * 1024,
        video_time_base: Some(ffmpeg::Rational::new(1, 1000)),
        audio_time_base: Some(ffmpeg::Rational::new(1, 1000)),
        last_seek_target_seconds: Mutex::new(0.0),
        stream_positions: Mutex::new((None, None)),
        reconnect_signal: None,
        after_reopen_for_reconnect_hook: None,
        after_reopen_for_seek_hook: None,
        control_wait_hook: None,
    };

    // note_packet_position は state.stream_positions を触らず local_positions のみ更新する
    let mut local_positions: (Option<f64>, Option<f64>) = (None, None);
    let mut video_pkt = Packet::new(16);
    video_pkt.set_pts(Some(3500));
    note_packet_position(&state, &mut local_positions, 0, &video_pkt);

    let mut audio_pkt = Packet::new(16);
    audio_pkt.set_dts(Some(4200));
    note_packet_position(&state, &mut local_positions, 1, &audio_pkt);

    let no_ts_pkt = Packet::new(16);
    note_packet_position(&state, &mut local_positions, 0, &no_ts_pkt);
    note_packet_position(&state, &mut local_positions, 99, &video_pkt);

    assert_eq!(local_positions, (Some(2.5), Some(3.2)));
    assert_eq!(current_stream_pts(local_positions), Some(2.5));
    assert_eq!(max_stream_pts(local_positions), Some(3.2));
    assert_eq!(resume_position_after_reopen(&state, local_positions), 2.5);
    assert_eq!(
        *crate::sync::lock_or_recover(&state.stream_positions),
        (None, None),
        "定常の PTS 更新で state.stream_positions へ書き込まないこと"
    );

    // reset_positions_for_seek は両方リセットし、last_seek_target_seconds を更新する
    *crate::sync::lock_or_recover(&state.stream_positions) = local_positions;
    reset_positions_for_seek(&state, &mut local_positions, 42.0);
    assert_eq!(local_positions, (None, None));
    assert_eq!(
        *crate::sync::lock_or_recover(&state.stream_positions),
        (None, None)
    );
    assert_eq!(resume_position_after_reopen(&state, local_positions), 42.0);

    // process_control (Seek 成功) で local_positions と state.stream_positions を同期リセット
    let mut ictx = open_media_input_with_interrupts(
        &local_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("テスト用入力のオープンに成功すること");
    let mut eof = true;
    local_positions = (Some(5.0), Some(6.0));
    *crate::sync::lock_or_recover(&state.stream_positions) = local_positions;
    state.pending_controls.store(1, Ordering::SeqCst);
    let (seek_tx, seek_rx) = mpsc::channel();
    assert!(process_control(
        &mut ictx,
        &state,
        DemuxControl::Seek {
            target_seconds: 0.0,
            cache_leading_frames: false,
            ack: seek_tx,
        },
        &mut eof,
        &mut local_positions,
    ));
    assert_eq!(seek_rx.recv().expect("seek ack"), Ok(1));
    assert_eq!(state.generation.load(Ordering::Acquire), 1);
    assert!(!eof);
    assert_eq!(local_positions, (None, None));
    assert_eq!(
        *crate::sync::lock_or_recover(&state.stream_positions),
        (None, None)
    );

    // JumpToLive 非ライブ拒否時は local_positions をリセットしない
    local_positions = (Some(7.0), Some(8.0));
    state.pending_controls.store(1, Ordering::SeqCst);
    let (jtl_fail_tx, jtl_fail_rx) = mpsc::channel();
    assert!(!process_control(
        &mut ictx,
        &state,
        DemuxControl::JumpToLive {
            jump_id: 1,
            target_master_seconds: 0.0,
            aborted: Arc::new(AtomicBool::new(false)),
            ack: jtl_fail_tx,
            two_phase: None,
        },
        &mut eof,
        &mut local_positions,
    ));
    assert!(jtl_fail_rx.recv().expect("jtl fail ack").is_err());
    assert_eq!(local_positions, (Some(7.0), Some(8.0)));

    // JumpToLive 成功時は local_positions と state.stream_positions を同期リセット
    state.is_live = true;
    *crate::sync::lock_or_recover(&state.stream_positions) = local_positions;
    state.pending_controls.store(1, Ordering::SeqCst);
    let (jtl_tx, jtl_rx) = mpsc::channel();
    assert!(process_control(
        &mut ictx,
        &state,
        DemuxControl::JumpToLive {
            jump_id: 2,
            target_master_seconds: 10.0,
            aborted: Arc::new(AtomicBool::new(false)),
            ack: jtl_tx,
            two_phase: None,
        },
        &mut eof,
        &mut local_positions,
    ));
    assert!(jtl_rx.recv().expect("jtl ok ack").is_ok());
    assert_eq!(local_positions, (None, None));
    assert_eq!(
        *crate::sync::lock_or_recover(&state.stream_positions),
        (None, None)
    );

    // attempt_reconnect_episode (ライブ / VOD) 成功時に state.stream_positions をリセット
    *crate::sync::lock_or_recover(&state.stream_positions) = (Some(9.0), Some(9.5));
    assert_eq!(
        attempt_reconnect_episode(&mut ictx, &state, "simulated live drop", 0.0, 1),
        ReconnectEpisodeOutcome::Reconnected
    );
    assert_eq!(
        *crate::sync::lock_or_recover(&state.stream_positions),
        (None, None)
    );

    state.is_live = false;
    state.origin_seconds = 0.0;
    *crate::sync::lock_or_recover(&state.stream_positions) = (Some(1.0), Some(1.5));
    assert_eq!(
        attempt_reconnect_episode(&mut ictx, &state, "simulated vod drop", 0.0, 1),
        ReconnectEpisodeOutcome::Reconnected
    );
    assert_eq!(
        *crate::sync::lock_or_recover(&state.stream_positions),
        (None, None)
    );
}

#[test]
fn demux_lock_04_peer_empty_reevaluation_resumes_overflow_push_on_packet_and_control_drain() {
    let base_capacity = 2048;
    let overflow_capacity = base_capacity + 4096;

    // 映像→音声・音声→映像の双方向で、通常上限に収まらない追加パケットが
    // 相手キュー最後のパケット消費をきっかけに追加枠で再開すること。
    for reverse in [false, true] {
        let shared = Arc::new(SharedPacketMemory::new(base_capacity));
        let producer = Arc::new(DemuxPacketStream::new(Arc::clone(&shared), None));
        let peer = Arc::new(DemuxPacketStream::new(Arc::clone(&shared), None));
        let (video_q, audio_q) = if reverse {
            (&peer, &producer)
        } else {
            (&producer, &peer)
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(AtomicBool::new(false));

        // 1000+256=1256 と 400+256=656 で計 1912 <= 2048。
        // 次の 800+256=1056 は相手解放後でも 1256+1056=2312 > 2048 のため追加枠が必須。
        assert!(producer.push_packet(Packet::new(1000), &cancel, &interrupt, None, None));
        assert!(peer.push_packet(Packet::new(400), &cancel, &interrupt, None, None));
        assert!(!video_q.is_empty_atomic());
        assert!(!audio_q.is_empty_atomic());

        let p = Arc::clone(&producer);
        let other = Arc::clone(&peer);
        let c = Arc::clone(&cancel);
        let i = Arc::clone(&interrupt);
        let handle = std::thread::spawn(move || {
            p.push_packet(
                Packet::new(800),
                &c,
                &i,
                None,
                Some((other.as_ref(), overflow_capacity)),
            )
        });
        assert!(
            shared.wait_until_acquire_blocked(1, &cancel, Duration::from_secs(2)),
            "reverse={reverse}: 相手キュー非空時は共有上限で待機すること"
        );
        assert!(matches!(peer.pop(), Some(DemuxEvent::Packet(_))));
        assert!(peer.is_empty_atomic());
        assert!(
            handle.join().expect("pusher join"),
            "reverse={reverse}: 相手キュー空遷移後に追加枠で再開すること"
        );
    }

    // 最後の相手イベントが容量ゼロの制御イベントでも全 4 空遷移経路で起床・再開すること。
    for mode in ["pop", "pop_control_or_wait", "clear", "close"] {
        let shared = Arc::new(SharedPacketMemory::new(base_capacity));
        let producer = Arc::new(DemuxPacketStream::new(Arc::clone(&shared), None));
        let peer = Arc::new(DemuxPacketStream::new(Arc::clone(&shared), None));
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(AtomicBool::new(false));

        // 1500+256=1756、次の 500+256=756 で 2512 > 2048（追加枠 6144 以内）。
        assert!(producer.push_packet(Packet::new(1500), &cancel, &interrupt, None, None));
        peer.push_control(DemuxEvent::Eof);
        assert!(!peer.is_empty_atomic());

        let p = Arc::clone(&producer);
        let other = Arc::clone(&peer);
        let c = Arc::clone(&cancel);
        let i = Arc::clone(&interrupt);
        let handle = std::thread::spawn(move || {
            p.push_packet(
                Packet::new(500),
                &c,
                &i,
                None,
                Some((other.as_ref(), overflow_capacity)),
            )
        });
        assert!(
            shared.wait_until_acquire_blocked(1, &cancel, Duration::from_secs(2)),
            "mode={mode}: 制御イベント滞留中は待機すること"
        );
        match mode {
            "pop" => assert!(matches!(peer.pop(), Some(DemuxEvent::Eof))),
            "pop_control_or_wait" => {
                assert!(matches!(
                    peer.pop_control_or_wait(&cancel),
                    Some(DemuxEvent::Eof)
                ));
            }
            "clear" => peer.clear(),
            "close" => peer.close(),
            _ => unreachable!(),
        }
        assert!(peer.is_empty_atomic());
        assert!(
            handle.join().expect("control drain pusher join"),
            "mode={mode}: 容量ゼロ制御イベントの空遷移で通知取りこぼしなく再開すること"
        );
    }
}

#[test]
fn demux_recon_badge_01_signal_refcount_edges_for_two_streams() {
    let edges = Arc::new(Mutex::new(Vec::<bool>::new()));
    let edges_cb = Arc::clone(&edges);
    let signal = DemuxReconnectSignal::new(Some(Arc::new(move |active| {
        edges_cb.lock().expect("edges lock").push(active);
    })));

    assert!(!signal.is_active());
    assert!(edges.lock().expect("edges lock").is_empty());

    // 0 -> 1: on_edge(true) が 1 回だけ発火する。
    let video_scope = signal.enter_episode();
    assert!(signal.is_active());
    assert_eq!(*edges.lock().expect("edges lock"), vec![true]);

    // 1 -> 2: 2 本目（音声）の進入では重複通知しない。
    let audio_scope = signal.enter_episode();
    assert!(signal.is_active());
    assert_eq!(*edges.lock().expect("edges lock"), vec![true]);

    // 2 -> 1: 片側完了では活性を維持し、終了通知しない。
    drop(video_scope);
    assert!(signal.is_active());
    assert_eq!(*edges.lock().expect("edges lock"), vec![true]);

    // 1 -> 0: 最後のガード解放で on_edge(false) が 1 回だけ発火する。
    drop(audio_scope);
    assert!(!signal.is_active());
    assert_eq!(*edges.lock().expect("edges lock"), vec![true, false]);

    // 再進入でも 0 -> 1 -> 0 のエッジが正確に発火する。
    let retry_scope = signal.enter_episode();
    assert!(signal.is_active());
    drop(retry_scope);
    assert!(!signal.is_active());
    assert_eq!(
        *edges.lock().expect("edges lock"),
        vec![true, false, true, false]
    );
}

#[test]
fn demux_recon_badge_02_attempt_reconnect_episode_all_outcomes_and_prechecks() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let clip = TempTestFile::new("mkv");
    generate_av_clip(clip.path());
    let local_input = MediaInput::local(clip.path());

    let make_signal = || {
        let edges = Arc::new(Mutex::new(Vec::<bool>::new()));
        let edges_cb = Arc::clone(&edges);
        let signal = Arc::new(DemuxReconnectSignal::new(Some(Arc::new(move |active| {
            edges_cb.lock().expect("edges lock").push(active);
        }))));
        (signal, edges)
    };
    let open_local = || {
        open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期ローカルオープンに成功すること")
    };

    // 1) 事前 cancel=true はスコープへ入らず on_edge を発火しない。
    {
        let (signal, edges) = make_signal();
        let (mut state, _) = build_i512_reconnect_test_state(local_input.clone());
        state.reconnect_signal = Some(Arc::clone(&signal));
        state.cancel.store(true, Ordering::Release);
        let mut ictx = open_local();
        assert_eq!(
            attempt_reconnect_episode(&mut ictx, &state, "pre-cancel", 0.0, 1),
            ReconnectEpisodeOutcome::Cancelled
        );
        assert!(!signal.is_active());
        assert!(edges.lock().expect("edges lock").is_empty());
    }

    // 2) 事前 interrupt=true はスコープへ入らず on_edge を発火しない。
    {
        let (signal, edges) = make_signal();
        let (mut state, _) = build_i512_reconnect_test_state(local_input.clone());
        state.reconnect_signal = Some(Arc::clone(&signal));
        state.interrupt.store(true, Ordering::Release);
        let mut ictx = open_local();
        assert_eq!(
            attempt_reconnect_episode(&mut ictx, &state, "pre-interrupt", 0.0, 1),
            ReconnectEpisodeOutcome::Interrupted
        );
        assert!(!signal.is_active());
        assert!(edges.lock().expect("edges lock").is_empty());
    }

    // 3) Reconnected: 実行中は active=true、返却後は false・エッジは [true, false]。
    {
        let (signal, edges) = make_signal();
        let (mut state, _) = build_i512_reconnect_test_state(local_input.clone());
        state.reconnect_signal = Some(Arc::clone(&signal));
        let hook_observed = Arc::new(AtomicBool::new(false));
        let hook_observed_cb = Arc::clone(&hook_observed);
        state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
            let active = st.reconnect_signal.as_ref().is_some_and(|s| s.is_active());
            hook_observed_cb.store(active, Ordering::Release);
        }));
        let mut ictx = open_local();
        assert_eq!(
            attempt_reconnect_episode(&mut ictx, &state, "simulated drop", 0.0, 1),
            ReconnectEpisodeOutcome::Reconnected
        );
        assert!(hook_observed.load(Ordering::Acquire));
        assert!(!signal.is_active());
        assert_eq!(*edges.lock().expect("edges lock"), vec![true, false]);
    }

    // 4) Interrupted: 再オープン後の割り込みでも実行中は active=true、返却後は false。
    {
        let (signal, edges) = make_signal();
        let (mut state, _) = build_i512_reconnect_test_state(local_input.clone());
        state.reconnect_signal = Some(Arc::clone(&signal));
        let hook_observed = Arc::new(AtomicBool::new(false));
        let hook_observed_cb = Arc::clone(&hook_observed);
        state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
            let active = st.reconnect_signal.as_ref().is_some_and(|s| s.is_active());
            hook_observed_cb.store(active, Ordering::Release);
            st.pending_controls.fetch_add(1, Ordering::SeqCst);
            st.interrupt.store(true, Ordering::SeqCst);
        }));
        let mut ictx = open_local();
        assert_eq!(
            attempt_reconnect_episode(&mut ictx, &state, "simulated drop", 0.0, 1),
            ReconnectEpisodeOutcome::Interrupted
        );
        assert!(hook_observed.load(Ordering::Acquire));
        assert!(!signal.is_active());
        assert_eq!(*edges.lock().expect("edges lock"), vec![true, false]);
    }

    // 5) Cancelled: 再オープン後のキャンセルでも実行中は active=true、返却後は false。
    {
        let (signal, edges) = make_signal();
        let (mut state, _) = build_i512_reconnect_test_state(local_input.clone());
        state.reconnect_signal = Some(Arc::clone(&signal));
        let hook_observed = Arc::new(AtomicBool::new(false));
        let hook_observed_cb = Arc::clone(&hook_observed);
        state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
            let active = st.reconnect_signal.as_ref().is_some_and(|s| s.is_active());
            hook_observed_cb.store(active, Ordering::Release);
            st.cancel.store(true, Ordering::SeqCst);
        }));
        let mut ictx = open_local();
        assert_eq!(
            attempt_reconnect_episode(&mut ictx, &state, "simulated drop", 0.0, 1),
            ReconnectEpisodeOutcome::Cancelled
        );
        assert!(hook_observed.load(Ordering::Acquire));
        assert!(!signal.is_active());
        assert_eq!(*edges.lock().expect("edges lock"), vec![true, false]);
    }

    // 6) Failed: 確定 HTTP 404 応答を返すループバックサーバで、応答返却前に active=true を同期検証する。
    {
        let (signal, edges) = make_signal();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server_signal = Arc::clone(&signal);
        let server_edges = Arc::clone(&edges);
        let server_join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept loopback");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let active = server_signal.is_active();
            let seen_edges = server_edges.lock().expect("edges lock").clone();
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
            (active, seen_edges)
        });
        let remote_input = MediaInput::remote(
            format!("http://{addr}/missing.mkv"),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let (mut state, _) = build_i512_reconnect_test_state(remote_input);
        state.reconnect_signal = Some(Arc::clone(&signal));
        let mut ictx = open_local();
        assert_eq!(
            attempt_reconnect_episode(&mut ictx, &state, "simulated drop", 0.0, 1),
            ReconnectEpisodeOutcome::Failed
        );
        let (observed_active, seen_edges) = server_join.join().expect("server join");
        assert!(observed_active);
        assert_eq!(seen_edges, vec![true]);
        assert!(!signal.is_active());
        assert_eq!(*edges.lock().expect("edges lock"), vec![true, false]);
    }
}

#[test]
fn pm04_stream_duration_excludes_nopts_and_non_positive() {
    assert_eq!(
        valid_stream_duration(
            ffmpeg::ffi::AV_NOPTS_VALUE,
            ffmpeg::Rational::new(1, 90_000)
        ),
        0.0
    );
    assert_eq!(
        valid_stream_duration(0, ffmpeg::Rational::new(1, 90_000)),
        0.0
    );
    assert_eq!(
        valid_stream_duration(-100, ffmpeg::Rational::new(1, 90_000)),
        0.0
    );
    assert_eq!(
        valid_stream_duration(90_000, ffmpeg::Rational::new(1, 0)),
        0.0
    );
    assert_eq!(
        valid_stream_duration(90_000, ffmpeg::Rational::new(-1, 1000)),
        0.0
    );
    assert_eq!(
        valid_stream_duration(90_000, ffmpeg::Rational::new(0, 1)),
        0.0
    );
    assert_eq!(
        valid_stream_duration(90_000, ffmpeg::Rational::new(1, 90_000)),
        1.0
    );
}

#[test]
fn pm05_seek_interrupted_after_reopen_skips_eof_and_stale_error_event() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let clip = TempTestFile::new("flv");
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64:r=10:d=3.0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=3.0",
            "-c:v",
            "flv1",
            "-c:a",
            "aac",
        ])
        .arg(clip.path())
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "テスト用 flv クリップ生成に失敗");
    let clip_bytes = std::fs::read(clip.path()).expect("read clip");

    // 途中切断なしの seekable=0 の HTTP 入力で初回 perform_seek を失敗させ、
    // ローカル clip への reopen_input 成功後にフックで pending_controls=1 を立てる。
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_server_thread = Arc::clone(&stop_server);
    let server = thread::spawn(move || {
        while !stop_server_thread.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            if stop_server_thread.load(Ordering::Acquire) {
                break;
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                clip_bytes.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&clip_bytes);
            let _ = stream.flush();
        }
    });

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    lavf.insert("seekable".to_string(), "0".to_string());
    let remote_input = MediaInput::remote(
        format!("http://{addr}/nonseekable.flv"),
        BTreeMap::new(),
        lavf,
    );
    let mut ictx = open_media_input_with_interrupts(
        &remote_input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("open non-seekable http input");

    let (mut state, video_stream) = build_i512_reconnect_test_state(MediaInput::local(clip.path()));
    state.duration_seconds = 3.0;
    let hook_called = Arc::new(AtomicBool::new(false));
    let hook_called_cb = Arc::clone(&hook_called);
    state.after_reopen_for_seek_hook = Some(Arc::new(move |st| {
        hook_called_cb.store(true, Ordering::Release);
        st.pending_controls.store(1, Ordering::SeqCst);
    }));
    state.pending_controls.store(1, Ordering::SeqCst);

    let mut eof = false;
    let mut local_positions = (None, None);
    let (ack_tx, ack_rx) = mpsc::channel();
    let succeeded = process_control(
        &mut ictx,
        &state,
        DemuxControl::Seek {
            target_seconds: 2.5,
            cache_leading_frames: false,
            ack: ack_tx,
        },
        &mut eof,
        &mut local_positions,
    );

    stop_server.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    let ack_result = ack_rx.recv().expect("seek ack");
    assert!(
        hook_called.load(Ordering::Acquire),
        "reopen 後のフックが呼ばれること (succeeded={succeeded}, ack={ack_result:?})"
    );
    assert!(!succeeded);
    assert!(ack_result.is_err());
    assert_eq!(
        state.generation.load(Ordering::Acquire),
        0,
        "reopen 後の中断では generation を進めないこと"
    );
    assert!(!eof, "reopen 後の中断では eof=true にしないこと");
    assert!(
        video_stream.is_empty(),
        "reopen 後の中断では旧 DemuxEvent::Error を送出しないこと"
    );
}

fn build_bounded_control_test_demuxer(
    control_tx: mpsc::SyncSender<DemuxControl>,
    join: Option<thread::JoinHandle<()>>,
) -> SharedPacketDemuxer {
    SharedPacketDemuxer {
        control_tx,
        cancel: Arc::new(AtomicBool::new(false)),
        interrupt: Arc::new(AtomicBool::new(false)),
        pending_controls: Arc::new(AtomicUsize::new(0)),
        generation: Arc::new(AtomicU64::new(0)),
        origin_seconds: 0.0,
        live_pts_anchor: None,
        memory: Arc::new(SharedPacketMemory::new(1024)),
        video_queue: None,
        audio_queue: None,
        streams: Vec::new(),
        join: Mutex::new(join),
    }
}

#[test]
fn demux_control_channel_enforces_bound_rolls_back_and_stops_without_deadlock() {
    // 1) 容量上限到達時のバックプレッシャー・pending_controls/interrupt ロールバック検証
    let (control_tx, control_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);
    let demuxer = build_bounded_control_test_demuxer(control_tx.clone(), None);
    for _ in 0..DEMUX_CONTROL_CHANNEL_CAPACITY {
        control_tx
            .try_send(DemuxControl::Stop)
            .expect("fill bounded control channel");
    }

    let seek_err = demuxer
        .seek_with_cache_mode(1.0, false)
        .expect_err("full queue must fail fast on seek");
    assert!(
        seek_err.to_string().contains("満杯"),
        "unexpected seek error: {seek_err}"
    );
    assert_eq!(demuxer.pending_controls.load(Ordering::SeqCst), 0);
    assert!(!demuxer.interrupt.load(Ordering::SeqCst));
    assert_eq!(
        demuxer.generation().load(Ordering::Acquire),
        0,
        "rejected seek must not advance generation"
    );

    // PLAYER-03: 拒否 seek 連打中に別スレッドから generation を連続監視しても一時遷移を観測しないこと
    let stop_watch = Arc::new(AtomicBool::new(false));
    let observed_nonzero = Arc::new(AtomicBool::new(false));
    let watch_gen = demuxer.generation();
    let watch_stop = Arc::clone(&stop_watch);
    let watch_hit = Arc::clone(&observed_nonzero);
    let watcher = thread::spawn(move || {
        while !watch_stop.load(Ordering::Acquire) {
            if watch_gen.load(Ordering::Acquire) != 0 {
                watch_hit.store(true, Ordering::Release);
                break;
            }
            std::hint::spin_loop();
        }
    });
    for _ in 0..200 {
        let _ = demuxer.seek_with_cache_mode(1.0, false);
    }
    stop_watch.store(true, Ordering::Release);
    watcher.join().expect("generation watcher thread");
    assert!(
        !observed_nonzero.load(Ordering::Acquire),
        "rejected seek must never expose a transient generation bump"
    );

    let jtl_err = demuxer
        .jump_to_live_with_timeout(1, 0.0, Duration::from_secs(1))
        .expect_err("full queue must fail fast on jump_to_live");
    assert!(
        jtl_err.to_string().contains("満杯"),
        "unexpected jump_to_live error: {jtl_err}"
    );
    assert_eq!(demuxer.pending_controls.load(Ordering::SeqCst), 0);
    assert!(!demuxer.interrupt.load(Ordering::SeqCst));

    let prep_err = match demuxer.prepare_live_jump_with_timeout(2, 0.0, Duration::from_secs(1)) {
        Ok(_) => panic!("full queue must fail fast on prepare_live_jump"),
        Err(err) => err,
    };
    assert!(
        prep_err.to_string().contains("満杯"),
        "unexpected prepare_live_jump error: {prep_err}"
    );
    assert_eq!(demuxer.pending_controls.load(Ordering::SeqCst), 0);
    assert!(!demuxer.interrupt.load(Ordering::SeqCst));

    // 2) キュー満杯状態でも request_stop() がデッドロックせず cancel/interrupt を確定し、
    // 停止後の enqueue_control 失敗ロールバックが interrupt を消さないこと
    demuxer.request_stop();
    assert!(demuxer.cancel.load(Ordering::Acquire));
    assert!(demuxer.interrupt.load(Ordering::Acquire));
    assert!(demuxer.enqueue_control(DemuxControl::Stop).is_err());
    assert_eq!(demuxer.pending_controls.load(Ordering::SeqCst), 0);
    assert!(
        demuxer.interrupt.load(Ordering::SeqCst),
        "failed enqueue rollback must preserve stop interrupt when cancel is true"
    );

    // 3) receiver 切断時のエラー応答とロールバック（generation 含む）検証
    drop(control_rx);
    let (closed_tx, closed_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);
    drop(closed_rx);
    let closed_demuxer = build_bounded_control_test_demuxer(closed_tx, None);
    let closed_err = closed_demuxer
        .seek_with_cache_mode(2.0, false)
        .expect_err("disconnected queue must fail");
    assert!(
        closed_err.to_string().contains("閉じています"),
        "unexpected closed error: {closed_err}"
    );
    assert_eq!(closed_demuxer.pending_controls.load(Ordering::SeqCst), 0);
    assert!(!closed_demuxer.interrupt.load(Ordering::SeqCst));
    assert_eq!(
        closed_demuxer.generation().load(Ordering::Acquire),
        0,
        "disconnected seek must not advance generation"
    );
}

#[test]
fn demux_stop_with_full_control_queue_skips_queued_seeks_and_drains_cleanly() {
    let clip = TempTestFile::new("mp4");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());
    let ictx = open_media_input_with_interrupts(
        &input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("open local test clip");
    let (state, _video_stream) = build_i512_reconnect_test_state(input);
    let (control_tx, control_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);

    let mut ack_rxs = Vec::with_capacity(DEMUX_CONTROL_CHANNEL_CAPACITY);
    for i in 0..DEMUX_CONTROL_CHANNEL_CAPACITY {
        let (ack_tx, ack_rx) = mpsc::channel();
        state.pending_controls.fetch_add(1, Ordering::SeqCst);
        control_tx
            .try_send(DemuxControl::Seek {
                target_seconds: 1.0 + i as f64 * 0.01,
                cache_leading_frames: false,
                ack: ack_tx,
            })
            .expect("fill control queue with seeks");
        ack_rxs.push(ack_rx);
    }

    let demuxer = SharedPacketDemuxer {
        control_tx,
        cancel: Arc::clone(&state.cancel),
        interrupt: Arc::clone(&state.interrupt),
        pending_controls: Arc::clone(&state.pending_controls),
        generation: Arc::clone(&state.generation),
        origin_seconds: state.origin_seconds,
        live_pts_anchor: None,
        memory: Arc::new(SharedPacketMemory::new(1024)),
        video_queue: None,
        audio_queue: None,
        streams: Vec::new(),
        join: Mutex::new(None),
    };

    // キュー満杯の状態で request_stop() を先に呼んでもブロックせず、worker も未処理 Seek を実行せず即終了する
    demuxer.request_stop();
    let handle = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
    *crate::sync::lock_or_recover(&demuxer.join) = Some(handle);
    demuxer.stop();

    assert_eq!(
        demuxer.pending_controls.load(Ordering::SeqCst),
        DEMUX_CONTROL_CHANNEL_CAPACITY,
        "stopped demuxer must not enter process_control for queued seeks"
    );
    for (idx, ack_rx) in ack_rxs.into_iter().enumerate() {
        assert!(
            matches!(ack_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
            "stopped demuxer must drop queued Seek #{idx} without processing it"
        );
    }
}

/// DMX-CANCEL-01: `run_demux_thread` の `eof` 待機復帰後 `cancel` 分岐を決定論的に通過し、
/// 受信済み制御要求を `process_control` へ渡さず即終了することを確認する（#710）。
#[test]
fn dmx_cancel_01_after_eof_recv_skips_process_control() {
    let clip = TempTestFile::new("mp4");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());
    let ictx = open_media_input_with_interrupts(
        &input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("open local test clip");
    let (mut state, video_stream) = build_i512_reconnect_test_state(input);
    let hits = Arc::new(Mutex::new(Vec::new()));
    let hits_hook = Arc::clone(&hits);
    state.control_wait_hook = Some(Arc::new(move |st, point| {
        if point == ControlWaitPoint::EofRecv {
            crate::sync::lock_or_recover(&hits_hook).push(point);
            st.cancel.store(true, Ordering::SeqCst);
        }
    }));
    let pending_controls = Arc::clone(&state.pending_controls);
    let generation = Arc::clone(&state.generation);
    let (control_tx, control_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);
    let handle = thread::spawn(move || run_demux_thread(ictx, state, control_rx));

    // EOF 到達を確定させてから制御要求を送る（フックが EofRecv 到達直後に cancel を立てる）
    drain_until_eof(&video_stream);
    let (ack_tx, ack_rx) = mpsc::channel();
    pending_controls.fetch_add(1, Ordering::SeqCst);
    control_tx
        .send(DemuxControl::Seek {
            target_seconds: 0.1,
            cache_leading_frames: false,
            ack: ack_tx,
        })
        .expect("send seek after eof");
    handle.join().expect("demux thread exit");

    assert_eq!(
        *crate::sync::lock_or_recover(&hits),
        vec![ControlWaitPoint::EofRecv]
    );
    assert_eq!(pending_controls.load(Ordering::SeqCst), 1);
    assert_eq!(generation.load(Ordering::Acquire), 0);
    assert!(matches!(
        ack_rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

/// DMX-CANCEL-02: `run_demux_thread` の `try_recv()` ドレインループ内 `cancel` 分岐を
/// 決定論的に通過し、残余の制御要求を `process_control` へ渡さず即終了することを確認する（#710）。
#[test]
fn dmx_cancel_02_during_try_recv_drain_skips_process_control() {
    let clip = TempTestFile::new("mp4");
    generate_av_clip(clip.path());
    let input = MediaInput::local(clip.path());
    let ictx = open_media_input_with_interrupts(
        &input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("open local test clip");
    let (mut state, _video_stream) = build_i512_reconnect_test_state(input);
    let hits = Arc::new(Mutex::new(Vec::new()));
    let hits_hook = Arc::clone(&hits);
    state.control_wait_hook = Some(Arc::new(move |st, point| {
        if point == ControlWaitPoint::TryRecvDrain {
            crate::sync::lock_or_recover(&hits_hook).push(point);
            st.cancel.store(true, Ordering::SeqCst);
        }
    }));
    let pending_controls = Arc::clone(&state.pending_controls);
    let generation = Arc::clone(&state.generation);
    let (control_tx, control_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);
    let mut ack_rxs = Vec::new();
    for target in [0.1, 0.15] {
        let (ack_tx, ack_rx) = mpsc::channel();
        pending_controls.fetch_add(1, Ordering::SeqCst);
        control_tx
            .try_send(DemuxControl::Seek {
                target_seconds: target,
                cache_leading_frames: false,
                ack: ack_tx,
            })
            .expect("enqueue seek");
        ack_rxs.push(ack_rx);
    }

    let handle = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
    handle.join().expect("demux thread exit");

    assert_eq!(
        *crate::sync::lock_or_recover(&hits),
        vec![ControlWaitPoint::TryRecvDrain]
    );
    assert_eq!(pending_controls.load(Ordering::SeqCst), 2);
    assert_eq!(generation.load(Ordering::Acquire), 0);
    for (idx, ack_rx) in ack_rxs.into_iter().enumerate() {
        assert!(
            matches!(ack_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
            "queued Seek #{idx} must not enter process_control after TryRecvDrain cancel"
        );
    }
}

/// DMX-CANCEL-03: `run_demux_thread` の再接続待機 `recv_timeout()` 復帰後 `cancel` 分岐を
/// 決定論的に通過し、受信済み制御要求を `process_control` へ渡さず即終了することを確認する（#710）。
#[test]
fn dmx_cancel_03_after_reconnect_recv_timeout_skips_process_control() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let clip = TempTestFile::new("flv");
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=64x64:r=10:d=3.0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=3.0",
            "-c:v",
            "flv1",
            "-c:a",
            "aac",
        ])
        .arg(clip.path())
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "テスト用 flv クリップ生成に失敗");
    let payload = std::fs::read(clip.path()).expect("read clip");
    let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits_srv = Arc::new(AtomicUsize::new(0));
    let stop_srv = Arc::new(AtomicBool::new(false));
    let hits_bg = Arc::clone(&hits_srv);
    let stop_bg = Arc::clone(&stop_srv);
    let payload_bg = payload.clone();
    let server = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_bg.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = stream else {
                break;
            };
            let mut buf = [0u8; 2048];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut buf);
            let hit = hits_bg.fetch_add(1, Ordering::AcqRel);
            let body = if hit == 0 {
                &payload_bg[..cut_at]
            } else {
                &payload_bg[..]
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload_bg.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });

    let mut lavf = BTreeMap::new();
    lavf.insert("reconnect".to_string(), "0".to_string());
    lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
    lavf.insert("seekable".to_string(), "0".to_string());
    let input = MediaInput::remote(format!("http://{addr}/stream.flv"), BTreeMap::new(), lavf);
    let ictx = open_media_input_with_interrupts(
        &input,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("open truncated remote flv");

    let (mut state, _video_stream) = build_i512_reconnect_test_state(input);
    state.duration_seconds = 3.0;
    state.after_reopen_for_reconnect_hook = Some(Arc::new(|st| {
        // reopen 成功直後に中断を成立させて needs_reopen=true 経路へ戻す
        st.pending_controls.store(1, Ordering::SeqCst);
        st.interrupt.store(true, Ordering::SeqCst);
    }));

    let (control_tx, control_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);
    let ack_rx_slot = Arc::new(Mutex::new(None));
    let ack_rx_hook = Arc::clone(&ack_rx_slot);
    let sent_seek = Arc::new(AtomicBool::new(false));
    let sent_seek_hook = Arc::clone(&sent_seek);
    let wait_hits = Arc::new(Mutex::new(Vec::new()));
    let wait_hits_hook = Arc::clone(&wait_hits);
    let control_tx_hook = control_tx.clone();
    state.control_wait_hook = Some(Arc::new(move |st, point| match point {
        ControlWaitPoint::BeforeReconnectRecvTimeout => {
            crate::sync::lock_or_recover(&wait_hits_hook).push(point);
            if !sent_seek_hook.swap(true, Ordering::AcqRel) {
                let (ack_tx, ack_rx) = mpsc::channel();
                *crate::sync::lock_or_recover(&ack_rx_hook) = Some(ack_rx);
                control_tx_hook
                    .try_send(DemuxControl::Seek {
                        target_seconds: 1.0,
                        cache_leading_frames: false,
                        ack: ack_tx,
                    })
                    .expect("send seek immediately before recv_timeout");
            }
        }
        ControlWaitPoint::ReconnectRecvTimeout => {
            crate::sync::lock_or_recover(&wait_hits_hook).push(point);
            st.cancel.store(true, Ordering::SeqCst);
        }
        ControlWaitPoint::EofRecv | ControlWaitPoint::TryRecvDrain => {}
    }));

    let pending_controls = Arc::clone(&state.pending_controls);
    let generation = Arc::clone(&state.generation);
    let handle = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
    handle.join().expect("demux thread exit");
    drop(control_tx);

    stop_srv.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert_eq!(
        *crate::sync::lock_or_recover(&wait_hits),
        vec![
            ControlWaitPoint::BeforeReconnectRecvTimeout,
            ControlWaitPoint::ReconnectRecvTimeout,
        ]
    );
    assert_eq!(pending_controls.load(Ordering::SeqCst), 1);
    assert_eq!(generation.load(Ordering::Acquire), 0);
    let ack_rx = crate::sync::lock_or_recover(&ack_rx_slot)
        .take()
        .expect("seek ack receiver must exist");
    assert!(matches!(
        ack_rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}
