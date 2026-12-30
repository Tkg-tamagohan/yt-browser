use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use super::*;
use crate::audio::{AudioSinkHandle, NullAudioSink};
use crate::error::YtbError;

fn default_shared_zero_copy_device() -> SharedZeroCopyDevice {
    #[cfg(windows)]
    {
        SharedZeroCopyDevice::default()
    }
    #[cfg(not(windows))]
    {
        SharedZeroCopyDevice
    }
}
#[allow(clippy::too_many_arguments)]
fn load_media_file(
    path: &Path,
    output_spec: crate::model::AudioSpec,
    start: f64,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_file_with_device(
        path,
        output_spec,
        start,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        default_shared_zero_copy_device(),
    )
}
#[allow(clippy::too_many_arguments)]
fn load_media_target_with_resolver(
    url: &str,
    output_spec: crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    resolver: &dyn StreamResolver,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_target_with_resolver_and_device(
        url,
        output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        default_shared_zero_copy_device(),
    )
}
#[allow(clippy::too_many_arguments)]
fn load_media_target_with_resolver_and_device(
    url: &str,
    output_spec: crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    resolver: &dyn StreamResolver,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    shared_device: SharedZeroCopyDevice,
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_target_with_resolver_and_device_hook(
        url,
        output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        shared_device,
        &|| {},
    )
}

static FFMPEG_DECODE_TEST_LOCK: Mutex<()> = Mutex::new(());

fn session() -> Arc<PlayerSession> {
    PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    )
}

struct SelectiveNullSink {
    inner: NullAudioSink,
    failing_outputs: std::sync::Mutex<Vec<String>>,
}

impl SelectiveNullSink {
    fn new(failing_outputs: &[&str]) -> Self {
        Self {
            inner: NullAudioSink::new(),
            failing_outputs: std::sync::Mutex::new(
                failing_outputs
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
            ),
        }
    }
}

impl AudioSink for SelectiveNullSink {
    fn spec(&self) -> crate::model::AudioSpec {
        self.inner.spec()
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.inner.start(playback, on_eof)
    }

    fn supports_output_device(&self, _device_name: &str) -> bool {
        true
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        if self
            .failing_outputs
            .lock()
            .expect("failing outputs poisoned")
            .iter()
            .any(|failing| failing == device_name)
        {
            return Err(YtbError::InvalidInput(format!(
                "test output is unavailable: {device_name}"
            )));
        }
        self.inner.start_on_device(playback, device_name, on_eof)
    }
}

fn ffmpeg_executable() -> std::path::PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.ffmpeg-cache")
                .join(if cfg!(windows) { "windows" } else { "linux" })
                .join("ffmpeg")
        });
    root.join("bin").join(if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    })
}

fn generate_sar_video(path: &Path) {
    let output = std::process::Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x48:rate=10:duration=0.5",
            "-vf",
            "setsar=2/1,format=yuv420p",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn session_with_sar_video() -> (tempfile::TempDir, Arc<PlayerSession>) {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("sar.mkv");
    generate_sar_video(&input);
    let session = session();
    let video = Arc::new(crate::ffmpeg::VideoPlaybackHandle::start(&input, 0.0).unwrap());
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.duration = Some(0.5);
        core.video = Some(video);
    }
    (temp, session)
}

fn test_audio_track(spec: crate::model::AudioSpec, seconds: f64) -> crate::model::AudioTrack {
    let frames = (f64::from(spec.sample_rate) * seconds) as usize;
    crate::model::AudioTrack {
        spec,
        samples: vec![0.0; frames * usize::from(spec.channels)],
        duration: seconds,
        title: "fallback-test".to_string(),
    }
}

#[test]
fn get_mpv_version_uses_ytb_player_prefix() {
    let session = session();
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("get_property"), Value::from("mpv-version")],
            request_id: Some(3),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert!(outcome
        .response
        .data
        .unwrap()
        .as_str()
        .unwrap()
        .starts_with("ytb-player "));
}

#[test]
fn observe_property_returns_initial_event_after_response() {
    let session = session();
    let outcome = session.handle_command(
        7,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(42),
                Value::from("pause"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert_eq!(outcome.events.len(), 1);
}

#[test]
fn p9c_hdr_002_tone_mapping_property_roundtrips_for_all_modes() {
    let session = session();
    for tone_mapping in ToneMapping::ALL {
        let set = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("tone-mapping"),
                    Value::from(tone_mapping.as_mpv_name()),
                ],
                request_id: Some(1),
            },
        );
        assert_eq!(set.response.error, "success", "{tone_mapping:?}");
        let get = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("tone-mapping")],
                request_id: Some(2),
            },
        );
        assert_eq!(
            get.response
                .data
                .and_then(|value| value.as_str().map(str::to_string)),
            Some(tone_mapping.as_mpv_name().to_string()),
            "{tone_mapping:?}"
        );
    }
}

#[test]
fn p9c_input_001_wheel_volume_event_updates_and_notifies_clamped_volume() {
    let session = session();
    session.configure_cache_options(None, None, 5.0);
    let observe = session.handle_command(
        7,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(42),
                Value::from("volume"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(observe.response.error, "success");
    let mut receiver = session.subscribe();
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(-1.0));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(95.0))
    );
    let event = receiver
        .try_recv()
        .expect("volume property-change が送出されること");
    let SessionEvent::Targeted { client_id, value } = event else {
        panic!("observer 向けイベントになること");
    };
    assert_eq!(client_id, 7);
    assert_eq!(value["event"], "property-change");
    assert_eq!(value["name"], "volume");
    assert_eq!(value["data"], 95.0);

    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(100.0));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(100.0))
    );
}

/// UX-B-03-VOL-01: 100% 超設定時に `AdjustVolumeTicks` が単調性を保ち、
/// 100% 以下へ降りた後は既存の上限 100% 契約（p9c_input_001）を維持することを検証する。
#[test]
fn ux_b_03_adjust_volume_ticks_preserves_monotonicity_above_100() {
    let session = session();
    session.configure_cache_options(None, None, 5.0);
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::SetVolume(120.0));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(120.0))
    );

    // 上げ操作（+1.0 tick）で 100% へ急減せず 120% 据え置きとなること
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(1.0));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(120.0))
    );
    assert_eq!(session.window_link.overlay_snapshot().volume, 120.0);

    // 下げ操作（-1.0 tick）で 100% へ一括落下せず 115% → 95% へ段階減衰すること
    for expected in [115.0, 110.0, 105.0, 100.0, 95.0] {
        session
            .window_link
            .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(-1.0));
        session.process_window_input_events();
        assert_eq!(
            session.property_value("volume"),
            Some(serde_json::json!(expected))
        );
    }

    // 100% 以下へ降りた後の通常上げ操作は従来どおり 100% で上限クランプされること
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(100.0));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(100.0))
    );
}

#[test]
fn p9c_input_002_comma_and_dot_events_drive_silent_frame_steps() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (_temp, session) = session_with_sar_video();
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::SilentFrameStep);
    session.process_window_input_events();
    let forward = session
        .property_value("time-pos")
        .and_then(|value| value.as_f64());
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    assert!(
        session.window_link.overlay_snapshot().pause,
        "再生中からの SilentFrameStep で overlay_snapshot().pause が true へ同期されること"
    );
    assert!(
        forward.is_some_and(|value| value > 0.0),
        ". 入力で 1 フレーム進むこと: {forward:?}"
    );

    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::SilentFrameBackStep);
    session.process_window_input_events();
    let backward = session
        .property_value("time-pos")
        .and_then(|value| value.as_f64());
    assert!(
        backward.is_some_and(|value| value < forward.unwrap()),
        ", 入力で 1 フレーム戻ること: forward={forward:?}, backward={backward:?}"
    );
    assert!(session.window_link.drain_input_events().is_empty());
}

#[test]
fn p9c_shot_001_concurrent_screenshots_reuse_renderer_and_write_valid_png() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (temp, session) = session_with_sar_video();
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let ready = {
            let core = session.core.lock().expect("session core poisoned");
            core.video
                .as_ref()
                .is_some_and(|video| video.shared().frame_for_screenshot(0.0).is_some())
        };
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "decode 済みフレームを待てること");
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = temp.path().join("shot.png");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| session.screenshot_to_file(&output, Some(1)));
        let second = scope.spawn(|| session.screenshot_to_file(&output, Some(2)));
        let first = first.join().expect("first screenshot thread");
        let second = second.join().expect("second screenshot thread");
        assert_eq!(first.response.error, "success");
        assert_eq!(second.response.error, "success");
    });
    assert!(session
        .offscreen_renderer
        .lock()
        .expect("offscreen renderer poisoned")
        .is_some());
    let png = std::fs::read(&output).expect("PNG が残ること");
    assert_eq!(&png[..8], [137, 80, 78, 71, 13, 10, 26, 10]);
    assert!(!std::fs::read_dir(temp.path())
        .expect("tempdir を読めること")
        .any(|entry| entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
}

#[test]
fn p9c_sar_001_video_params_and_video_out_params_report_display_aspect() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (_temp, session) = session_with_sar_video();
    for property in ["video-params", "video-out-params"] {
        let value = session.property_value(property).expect(property);
        assert_eq!(value["w"], 64);
        assert_eq!(value["h"], 48);
        assert_eq!(value["dw"], 128);
        assert_eq!(value["dh"], 48);
        assert!(
            (value["aspect"].as_f64().unwrap() - (8.0 / 3.0)).abs() < 0.0001,
            "{property}: {value}"
        );
    }
}

#[test]
fn unknown_property_uses_mpv_error_words() {
    let session = session();
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("get_property"), Value::from("unknown")],
            request_id: None,
        },
    );
    assert_eq!(outcome.response.error, "property unavailable");
}

#[test]
fn p7_hdr_006_tone_mapping_properties_roundtrip() {
    let session = session();
    let outcome = session.set_property("tone-mapping", Value::from("hable"), None);
    assert_eq!(outcome.response.error, "success");
    assert_eq!(
        session.property_value("tone-mapping"),
        Some(Value::from("hable"))
    );
    let outcome = session.set_property("hdr-compute-peak", Value::Bool(true), None);
    assert_eq!(outcome.response.error, "success");
    assert_eq!(
        session.property_value("hdr-compute-peak"),
        Some(Value::Bool(true))
    );
    let outcome = session.set_property("tone-mapping", Value::from("unknown"), None);
    assert_eq!(outcome.response.error, "invalid parameter");
}

#[test]
fn p6_ipc_001_window_properties_are_runtime_writable_and_observable() {
    let session = session();
    for (index, property) in [
        "fullscreen",
        "window-maximized",
        "geometry",
        "ontop",
        "border",
    ]
    .into_iter()
    .enumerate()
    {
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(80 + index as u64),
                    Value::from(property),
                ],
                request_id: Some(10 + index as u64),
            },
        );
        assert_eq!(outcome.response.error, "success", "{property}");
    }

    for (property, value, expected) in [
        ("fullscreen", Value::from(true), Value::from(true)),
        ("window-maximized", Value::from(true), Value::from(true)),
        (
            "geometry",
            Value::from("480x270-40-40"),
            Value::from("480x270-40-40"),
        ),
        ("ontop", Value::from(true), Value::from(true)),
        ("border", Value::from(false), Value::from(false)),
    ] {
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("set_property"), Value::from(property), value],
                request_id: Some(30),
            },
        );
        assert_eq!(outcome.response.error, "success", "{property}");
        assert!(
            outcome.events.iter().any(|event| match event {
                SessionEvent::Targeted { value, .. } => {
                    value.get("name").and_then(Value::as_str) == Some(property)
                        && value.get("data") == Some(&expected)
                }
                SessionEvent::Broadcast(_) => false,
            }),
            "{property} の property-change がありません"
        );
        assert_eq!(session.property_value(property), Some(expected));
    }

    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("geometry"),
                Value::from(""),
            ],
            request_id: Some(31),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert_eq!(session.property_value("geometry"), Some(Value::from("")));
}

#[test]
fn p6_geo_001_invalid_geometry_uses_mpv_error_words() {
    let session = session();
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("geometry"),
                Value::from("garbage"),
            ],
            request_id: Some(32),
        },
    );
    assert_eq!(outcome.response.error, "invalid parameter");
}

#[test]
fn p6_aud_001_device_switch_rebuilds_stream_without_rewinding_clock() {
    let session = session();
    let spec = session.sink.spec();
    let frames = spec.sample_rate as usize * 5;
    let track = crate::model::AudioTrack {
        spec,
        samples: vec![0.0; frames * usize::from(spec.channels)],
        duration: 5.0,
        title: "device-switch".to_string(),
    };
    session.finish_load(0, track, 0.0);
    let before = wait_for_time_pos(&session, 0.03);
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("audio-device"),
                Value::from("virtual-output"),
            ],
            request_id: Some(33),
        },
    );
    assert_eq!(outcome.response.error, "success");
    let playback = session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .clone()
        .expect("再生中であること");
    assert_eq!(playback.output_epoch(), 1);
    let after = playback.position_seconds();
    assert!(after + 1e-6 >= before, "before={before}, after={after}");
    let continued = wait_for_time_pos(&session, after + 0.01);
    assert!(continued >= after, "after={after}, continued={continued}");
    assert_eq!(
        session.property_value("audio-device"),
        Some(Value::from("virtual-output"))
    );
    session.stop_current_playback(false);
}

#[test]
fn p6_aud_007_unavailable_configured_device_falls_back_to_auto_on_load() {
    let sink = Arc::new(SelectiveNullSink::new(&["missing-output"]));
    let session = PlayerSession::new(sink.clone(), true, 100.0, 1.0, "missing-output".to_string());
    session.finish_load(0, test_audio_track(sink.spec(), 2.0), 0.0);
    assert_eq!(
        session.property_value("audio-device"),
        Some(Value::from("auto"))
    );
    let position = wait_for_time_pos(&session, 0.02);
    assert!(position > 0.0, "auto 退避後も再生位置が進むこと");
    session.stop_current_playback(false);
}

#[test]
fn p6_aud_008_failed_switch_and_restore_falls_back_to_auto_without_stopping_clock() {
    let sink = Arc::new(SelectiveNullSink::new(&["bad-output", "previous-output"]));
    let session = PlayerSession::new(sink.clone(), true, 100.0, 1.0, "auto".to_string());
    session.finish_load(0, test_audio_track(sink.spec(), 3.0), 0.0);
    let before = wait_for_time_pos(&session, 0.02);
    let observe = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(90),
                Value::from("audio-device"),
            ],
            request_id: Some(35),
        },
    );
    assert_eq!(observe.response.error, "success");
    session
        .core
        .lock()
        .expect("session core poisoned")
        .audio_device = "previous-output".to_string();
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("audio-device"),
                Value::from("bad-output"),
            ],
            request_id: Some(34),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert!(
        outcome.events.iter().any(|event| match event {
            SessionEvent::Targeted { value, .. } => {
                value.get("name").and_then(Value::as_str) == Some("audio-device")
                    && value.get("data") == Some(&Value::from("auto"))
            }
            SessionEvent::Broadcast(_) => false,
        }),
        "auto 退避の property-change がありません"
    );
    assert_eq!(
        session.property_value("audio-device"),
        Some(Value::from("auto"))
    );
    let continued = wait_for_time_pos(&session, before + 0.01);
    assert!(
        continued >= before,
        "before={before}, continued={continued}"
    );
    session.stop_current_playback(false);
}

fn wait_for_time_pos(session: &Arc<PlayerSession>, target: f64) -> f64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let position = session
            .property_value("time-pos")
            .and_then(|value| value.as_f64())
            .expect("time-pos が取得できること");
        if position >= target {
            return position;
        }
        assert!(
            Instant::now() < deadline,
            "time-pos が {target} へ達しません"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn loadfile_start_offset_is_not_counted_twice() {
    let session = session();
    let spec = session.sink.spec();
    let frames = (spec.sample_rate as usize) / 5;
    let track = crate::model::AudioTrack {
        spec,
        samples: vec![0.0; frames * usize::from(spec.channels)],
        duration: 0.2,
        title: "start-test".to_string(),
    };
    session.finish_load(0, track, 0.1);
    let position = session
        .property_value("time-pos")
        .and_then(|value| value.as_f64())
        .expect("time-pos が取得できること");
    assert!((0.09..0.14).contains(&position), "position={position}");
    assert!(position < 0.15, "position={position}");
    session.stop_current_playback(false);
}

#[test]
fn p3_fmt_001_ytdl_format_is_runtime_writable_and_observable() {
    let session = session();
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("ytdl-format"),
                Value::from("bestvideo[height<=720]+bestaudio/best"),
            ],
            request_id: Some(9),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert_eq!(
        session
            .property_value("ytdl-format")
            .and_then(|value| value.as_str().map(str::to_string)),
        Some("bestvideo[height<=720]+bestaudio/best".to_string())
    );
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("change-list"),
                Value::from("ytdl-raw-options"),
                Value::from("append"),
                Value::from("verbose="),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(outcome.response.error, "success");
    let (options, _) = session.current_ytdl_options();
    assert_eq!(options.raw_options, vec!["verbose=".to_string()]);
}

#[test]
fn p3_ipc_001_youtube_watch_url_uses_internal_ytdl_resolution() {
    assert!(should_resolve_with_ytdl(
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        true
    ));
    assert!(should_resolve_with_ytdl(
        "https://youtu.be/dQw4w9WgXcQ",
        true
    ));
    assert!(!should_resolve_with_ytdl(
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        false
    ));
    assert!(!should_resolve_with_ytdl("C:/media/av.mp4", true));
}

#[test]
fn p9_ytdl_101_stale_generation_does_not_emit_diagnostics_or_end_file() {
    let session = session();
    let mut events = session.subscribe();
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("request_log_messages"), Value::from("error")],
            request_id: Some(1),
        },
    );
    assert_eq!(outcome.response.error, "success");
    let stale_generation = session
        .core
        .lock()
        .expect("session core poisoned")
        .generation;
    session
        .core
        .lock()
        .expect("session core poisoned")
        .generation += 1;
    session.fail_load(
        stale_generation,
        "old load failed".to_string(),
        vec![YtdlDiagnostic {
            level: "error".to_string(),
            text: "ERROR: stale\n".to_string(),
        }],
    );
    assert!(
        events.try_recv().is_err(),
        "旧世代の loadfile イベントが配信されました"
    );
}

struct SequenceResolver {
    outcomes: Mutex<VecDeque<Result<StreamManifest, crate::error::YtbError>>>,
    calls: AtomicUsize,
}

impl StreamResolver for SequenceResolver {
    fn resolve(
        &self,
        _url: &str,
        _format_expression: &str,
    ) -> Result<StreamManifest, crate::error::YtbError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.outcomes
            .lock()
            .expect("resolver outcomes poisoned")
            .pop_front()
            .expect("resolver outcome remains")
    }
}

fn write_test_wav(path: &std::path::Path) {
    let sample_rate = 48_000_u32;
    let frames = 4_800_u32;
    let data_size = frames * 2;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_size.to_le_bytes());
    bytes.resize(bytes.len() + data_size as usize, 0);
    std::fs::write(path, bytes).unwrap();
}

fn audio_manifest(path: &std::path::Path) -> StreamManifest {
    StreamManifest {
        original_url: "https://www.youtube.com/watch?v=test".to_string(),
        title: "manifest-test".to_string(),
        duration_seconds: 0.1,
        is_live: false,
        raw_is_live: Some(false),
        raw_live_status: Some("not_live".to_string()),
        format_expression: "bestaudio".to_string(),
        selected_format_id: "audio".to_string(),
        video: None,
        audio: Some(crate::model::StreamSource {
            url: path.to_string_lossy().to_string(),
            format_id: "audio".to_string(),
            protocol: "file".to_string(),
            extension: "wav".to_string(),
            headers: Default::default(),
            codec: "pcm_s16le".to_string(),
            width: None,
            height: None,
            fps: None,
        }),
        subtitles: Vec::new(),
        expires_at_unix: None,
        resolution_args: Vec::new(),
    }
}

#[test]
fn p3_retry_001_forbidden_stream_is_resolved_exactly_once_more() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let wav = temp.path().join("audio.wav");
    write_test_wav(&wav);
    let resolver = SequenceResolver {
        outcomes: Mutex::new(VecDeque::from([
            Err(crate::error::YtbError::Ffmpeg(
                "HTTP 403 Forbidden".to_string(),
            )),
            Ok(audio_manifest(&wav)),
        ])),
        calls: AtomicUsize::new(0),
    };
    let media = load_media_target_with_resolver(
        "https://www.youtube.com/watch?v=test",
        crate::model::AudioSpec::null_default(),
        0.0,
        &YtdlOptions::default(),
        "bestaudio",
        &resolver,
        None,
        HwDecodeMode::No,
        crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
        DEFAULT_DEMUXER_MAX_BYTES,
    )
    .unwrap();
    assert_eq!(resolver.calls.load(Ordering::Acquire), 2);
    assert!(media.streaming_audio.is_some());
    assert_eq!(media.title, "manifest-test");
    if let Some(handle) = media.streaming_audio {
        handle.stop();
    }
}

#[test]
fn p3_retry_002_non_forbidden_error_is_not_resolved_again() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let resolver = SequenceResolver {
        outcomes: Mutex::new(VecDeque::from([Err(crate::error::YtbError::Ffmpeg(
            "network timeout".to_string(),
        ))])),
        calls: AtomicUsize::new(0),
    };
    assert!(load_media_target_with_resolver(
        "https://www.youtube.com/watch?v=test",
        crate::model::AudioSpec::null_default(),
        0.0,
        &YtdlOptions::default(),
        "bestaudio",
        &resolver,
        None,
        HwDecodeMode::No,
        crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
        DEFAULT_DEMUXER_MAX_BYTES,
    )
    .is_err());
    assert_eq!(resolver.calls.load(Ordering::Acquire), 1);
}
#[test]
fn p3_sec_003_youtube_url_detection_uses_host_and_path_boundaries() {
    assert!(should_resolve_with_ytdl(
        "https://www.youtube.com/watch?v=test",
        true
    ));
    assert!(should_resolve_with_ytdl("https://youtu.be/abc", true));
    assert!(should_resolve_with_ytdl(
        "https://www.youtube.com/shorts/abc",
        true
    ));
    assert!(should_resolve_with_ytdl(
        "HTTPS://www.youtube.com/watch?v=test&ab_channel=@handle",
        true
    ));
    for url in [
        "https://evil-youtube.com/watch?v=test",
        "https://youtube.com.evil/watch?v=test",
        "https://youtu.be.evil/abc",
        "https://user@youtube.com/watch?v=test",
        "ftp://www.youtube.com/watch?v=test",
        "https://www.youtube.com/watchevil",
        "https://www.youtube.com/shorts/",
        r"https://evil.example\.youtube.com/watch?v=1",
    ] {
        assert!(!should_resolve_with_ytdl(url, true), "{url}");
    }
}

#[test]
fn p3_error_001_non_forbidden_stream_error_emits_end_file_error_once() {
    let session = session();
    let mut events = session.subscribe();
    let spec = crate::model::AudioSpec::null_default();
    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 1.0,
        title: "stream".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback);
        core.duration = Some(1.0);
    }
    buffer.set_error("network timeout".to_string());
    session.emit_time_position_if_changed();
    let mut end_files = 0;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Broadcast(value) = event {
            if value.get("event").and_then(Value::as_str) == Some("end-file")
                && value.get("reason").and_then(Value::as_str) == Some("error")
            {
                end_files += 1;
            }
        }
    }
    assert_eq!(end_files, 1);
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .is_none());
    session.emit_time_position_if_changed();
    while events.try_recv().is_ok() {}
}
#[test]
fn p3_retry_004_resume_paused_state_is_preserved_across_reload() {
    let session = session();
    let track = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: vec![0.0; 96],
        duration: 0.001,
        title: "paused".to_string(),
    };
    let media = LoadedMedia {
        duration: track.duration,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: track.title.clone(),
        audio_track: Some(track),
        streaming_audio: None,
        video: None,
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.core.lock().expect("session core poisoned").pause = true;
    session.finish_media_load(0, media, 0.0, true, Vec::new());
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    let core = session.core.lock().expect("session core poisoned");
    assert!(core.pause);
    assert!(core.playback.as_ref().expect("playback").control().paused);
}
#[test]
fn p3_cancel_001_stale_spawn_does_not_replace_active_load_cancel() {
    let session = session();
    let current_cancel = Arc::new(AtomicBool::new(false));
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation = 1;
        core.active_load_cancel = Some(Arc::clone(&current_cancel));
    }
    session.spawn_load(0, " stale".to_string(), 0.0, false);
    let core = session.core.lock().expect("session core poisoned");
    assert!(core
        .active_load_cancel
        .as_ref()
        .is_some_and(|cancel| Arc::ptr_eq(cancel, &current_cancel)));
}

#[test]
fn p3_cancel_002_shutdown_spawn_is_not_registered() {
    let session = session();
    session.shutdown_tx.send_replace(true);
    session.spawn_load(0, "shutdown".to_string(), 0.0, false);
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .active_load_cancel
        .is_none());
}

#[test]
fn p3_load_001_source_and_retry_reset_move_with_load_generation() {
    let session = session();
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.stream_retry_used = true;
    }
    let (_, generation) =
        session.stop_current_playback_for_load("https://www.youtube.com/watch?v=test");
    let core = session.core.lock().expect("session core poisoned");
    assert_eq!(core.generation, generation);
    assert_eq!(
        core.source_url.as_deref(),
        Some("https://www.youtube.com/watch?v=test")
    );
    assert!(!core.stream_retry_used);
}

#[test]
fn p5_sid_001_same_source_load_preserves_sid_and_other_source_resets_it() {
    let session = session();
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=test".to_string());
        core.sid = SidSelection::Track(2);
    }
    session.stop_current_playback_for_load("https://www.youtube.com/watch?v=test");
    assert_eq!(
        session.core.lock().expect("session core poisoned").sid,
        SidSelection::Track(2)
    );

    session.stop_current_playback_for_load("https://www.youtube.com/watch?v=other");
    assert_eq!(
        session.core.lock().expect("session core poisoned").sid,
        SidSelection::No
    );
}

#[test]
fn p3_seek_003_emit_position_defers_stream_errors_until_seek_finishes() {
    let session = session();
    let mut events = session.subscribe();
    let spec = crate::model::AudioSpec::null_default();
    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 1.0,
        title: "stream".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback);
        core.duration = Some(1.0);
        core.seek_in_progress = true;
    }
    buffer.set_error("HTTP 403 Forbidden".to_string());
    session.emit_time_position_if_changed();
    assert!(events.try_recv().is_err());
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .is_some());
}

#[test]
fn p9d_notify_001_position_notifier_is_inactive_when_paused_or_unloaded() {
    assert!(!position_notifier_active(true, true));
    assert!(!position_notifier_active(false, false));
    assert!(position_notifier_active(false, true));
}

#[tokio::test]
async fn p9d_notify_002_position_notifier_handles_pre_notification_without_lost_wakeup() {
    let session = session();
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.pause = true;
    }
    assert!(
        !session.position_notifier_active(),
        "一時停止・未ロード時は 100ms 周期タイマが無効で、通知経路のみで起床すること"
    );
    let _ = session.observe_property(1, 1, "ontop", Some(1));
    let mut events = session.subscribe();

    // 本番 position notifier 起動前に通知を積み、事前通知が Lost Wakeup せず配送されることを検証する。
    session.window_link().set_ontop_from_ui(true);
    session.start_position_notifier();

    // 壁時計 sleep を使わずイベント受信駆動で待機し、timeout は退行時のハング防止上限としてのみ使う。
    let cases = [true, false, true];
    for (idx, expected) in cases.iter().copied().enumerate() {
        let ontop_ev = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ev = events.recv().await.expect("session event channel open");
                let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
                if value.get("name").and_then(Value::as_str) == Some("ontop") {
                    return value;
                }
            }
        })
        .await
        .expect("事前通知・連続通知を Lost Wakeup 無しで受け取れること");
        assert_eq!(ontop_ev.get("data"), Some(&Value::Bool(expected)));
        if let Some(&next) = cases.get(idx + 1) {
            session.window_link().set_ontop_from_ui(next);
        }
    }

    session.request_shutdown();
}

fn generate_av_video(path: &Path) {
    let output = std::process::Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x48:rate=10:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn p9e_load_001_local_video_uses_bounded_streaming_audio_without_memory_expansion() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mkv");
    generate_av_video(&input);
    let media = load_media_file(
        &input,
        crate::model::AudioSpec::null_default(),
        0.0,
        None,
        HwDecodeMode::No,
        crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
        DEFAULT_DEMUXER_MAX_BYTES,
    )
    .unwrap();
    let streaming = media
        .streaming_audio
        .as_ref()
        .expect("ローカル映像の音声が streaming decode であること");
    let track = media.audio_track.expect("音声トラックがあること");
    assert!(
        track.samples.is_empty(),
        "本番経路で全量メモリ展開しないこと"
    );
    assert_eq!(track.spec, streaming.output_spec());
    assert!(streaming.duration_seconds() > 0.0);
    streaming.stop();
    if let Some(video) = media.video {
        video.stop();
    }
}

#[test]
fn p9e_pause_001_pause_set_during_delayed_load_survives_file_loaded() {
    let session = session();
    let track = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: vec![0.0; 96],
        duration: 0.001,
        title: "delayed-pause".to_string(),
    };
    let media = LoadedMedia {
        duration: track.duration,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: track.title.clone(),
        audio_track: Some(track),
        streaming_audio: None,
        video: None,
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.core.lock().expect("session core poisoned").pause = true;
    session.finish_media_load(0, media, 0.0, false, Vec::new());
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    let core = session.core.lock().expect("session core poisoned");
    assert!(core.pause);
    assert!(core.playback.as_ref().expect("playback").control().paused);
}

#[test]
fn p9e_cache_001_paused_for_cache_transition_is_observable() {
    let session = session();
    let mut events = session.subscribe();
    let observe = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(55),
                Value::from("paused-for-cache"),
            ],
            request_id: Some(55),
        },
    );
    assert_eq!(observe.response.error, "success");
    let spec = crate::model::AudioSpec::null_default();
    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 1.0,
        title: "cache".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback);
        core.duration = Some(1.0);
    }
    session.emit_time_position_if_changed();
    let mut saw_true = false;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Targeted { value, .. } = event {
            saw_true |= value.get("name").and_then(Value::as_str) == Some("paused-for-cache")
                && value.get("data") == Some(&Value::Bool(true));
        }
    }
    assert!(saw_true, "バッファ枯渇開始の通知があること");
    buffer
        .push_samples(&vec![0.0; usize::from(spec.channels)], || false)
        .unwrap();
    session.emit_time_position_if_changed();
    let mut saw_false = false;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Targeted { value, .. } = event {
            saw_false |= value.get("name").and_then(Value::as_str) == Some("paused-for-cache")
                && value.get("data") == Some(&Value::Bool(false));
        }
    }
    assert!(saw_false, "バッファ回復の通知があること");
}

#[test]
fn cache_video_starved_01_suppresses_false_positive_within_frame_deadline() {
    use std::time::Duration;

    let fps30 = 1.0 / 30.0;
    let fresh = Some(Duration::from_millis(20));
    let stalled = Some(Duration::from_millis(160));
    // EOF またはキューに 1 枚以上ある場合は枯渇ではない。
    assert!(!is_video_starved(true, 0, None, None, 10.0, fps30, 1.0));
    assert!(!is_video_starved(
        true,
        0,
        Some(0.0),
        None,
        10.0,
        fps30,
        1.0
    ));
    assert!(!is_video_starved(false, 1, None, None, 10.0, fps30, 1.0));
    assert!(!is_video_starved(
        false,
        2,
        Some(0.0),
        None,
        10.0,
        fps30,
        1.0
    ));

    // 初回未提示・シーク直後（presented_pts == None）でキュー空なら枯渇扱い。
    assert!(is_video_starved(false, 0, None, None, 0.0, fps30, 1.0));

    // 30fps では stall_margin = max(2/30, 0.15) = 0.15s。
    assert!(!is_video_starved(
        false,
        0,
        Some(10.0),
        None,
        10.14,
        fps30,
        1.0
    ));
    assert!(!is_video_starved(
        false,
        0,
        Some(10.0),
        None,
        10.15,
        fps30,
        1.0
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(10.0),
        None,
        10.151,
        fps30,
        1.0
    ));

    // 映像遅延状態（#664: PTS 2 秒遅延）でも壁時計上で提示が進んでいれば枯渇扱いにしない。
    assert!(!is_video_starved(
        false,
        0,
        Some(98.0),
        fresh,
        100.0,
        fps30,
        1.0
    ));
    assert!(!is_video_starved(
        false,
        0,
        Some(98.0),
        Some(Duration::from_millis(150)),
        100.0,
        fps30,
        1.0
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(98.0),
        Some(Duration::from_millis(151)),
        100.0,
        fps30,
        1.0
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(98.0),
        stalled,
        100.0,
        fps30,
        1.0
    ));

    // 低 FPS（5fps）および再生速度による壁時計上限の変化を確認する。
    let fps5 = 0.2;
    assert!(!is_video_starved(
        false,
        0,
        Some(10.0),
        None,
        10.39,
        fps5,
        1.0
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(10.0),
        None,
        10.41,
        fps5,
        1.0
    ));
    assert!(!is_video_starved(
        false,
        0,
        Some(10.0),
        Some(Duration::from_millis(390)),
        12.0,
        fps5,
        1.0
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(10.0),
        Some(Duration::from_millis(410)),
        12.0,
        fps5,
        1.0
    ));
    assert!(!is_video_starved(
        false,
        0,
        Some(10.0),
        Some(Duration::from_millis(190)),
        12.0,
        fps5,
        2.0
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(10.0),
        Some(Duration::from_millis(210)),
        12.0,
        fps5,
        2.0
    ));
    assert!(!is_video_starved(
        false,
        0,
        Some(10.0),
        Some(Duration::from_millis(250)),
        12.0,
        fps30,
        0.25
    ));
    assert!(is_video_starved(
        false,
        0,
        Some(10.0),
        Some(Duration::from_millis(280)),
        12.0,
        fps30,
        0.25
    ));

    // 不正・非有限の frame_interval / speed は下限 0.15s / 1.0x へ安全にフォールバックする。
    for invalid in [0.0, -0.5, f64::NAN, f64::INFINITY] {
        assert!(!is_video_starved(
            false,
            0,
            Some(5.0),
            None,
            5.14,
            invalid,
            invalid
        ));
        assert!(is_video_starved(
            false,
            0,
            Some(5.0),
            None,
            5.16,
            invalid,
            invalid
        ));
        assert!(!is_video_starved(
            false,
            0,
            Some(5.0),
            Some(Duration::from_millis(140)),
            7.0,
            invalid,
            invalid
        ));
        assert!(is_video_starved(
            false,
            0,
            Some(5.0),
            Some(Duration::from_millis(160)),
            7.0,
            invalid,
            invalid
        ));
    }
}

#[test]
fn p9e_eof_001_video_only_wall_clock_duration_alone_does_not_emit_eof() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (temp, session) = session_with_sar_video();
    let _keep_temp = temp;
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.fallback_base = 0.5;
        core.fallback_started = Instant::now();
        assert!(fallback_position(&core) >= 0.5);
        assert!(
            !video_eof_reached(&core),
            "デコーダ EOF と未表示キュー空がそろうまでは EOF にしない"
        );
    }
    session.stop_current_playback(false);
}

#[test]
fn p9e_eof_002_headless_consumer_drains_late_frames_after_duration_clamp() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (temp, session) = session_with_sar_video();
    let _keep_temp = temp;
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.fallback_base = 0.5;
        core.fallback_started = Instant::now();
    }
    session.emit_time_position_if_changed();
    let video = {
        let core = session.core.lock().expect("session core poisoned");
        core.video.clone().expect("video")
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !video.shared().is_eof() {
        assert!(
            Instant::now() < deadline,
            "video decoder が EOF へ達すること"
        );
        std::thread::yield_now();
    }
    session.emit_time_position_if_changed();
    let core = session.core.lock().expect("session core poisoned");
    assert!(
        core.eof_reached,
        "duration 到達後も後到着フレームを消費して EOF へ進むこと"
    );
    drop(core);
    session.stop_current_playback(false);
}

#[test]
fn p9e_eof_003_tail_frame_pts_beyond_duration_is_consumed_before_eof() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (temp, session) = session_with_sar_video();
    let _keep_temp = temp;
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.duration = Some(0.35);
        core.fallback_base = 0.41;
        core.fallback_started = Instant::now();
    }
    let video = {
        let core = session.core.lock().expect("session core poisoned");
        core.video.clone().expect("video")
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !video.shared().is_eof() {
        assert!(
            Instant::now() < deadline,
            "video decoder が EOF へ達すること"
        );
        std::thread::yield_now();
    }
    session.emit_time_position_if_changed();
    let core = session.core.lock().expect("session core poisoned");
    assert!(
        core.eof_reached,
        "duration を超える末尾 PTS も未クランプ時刻で消費できること"
    );
    drop(core);
    session.stop_current_playback(false);
}

#[test]
fn v41_tel_001_frame_drop_count_none_when_idle_and_reports_dropped_frames_when_playing() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let idle = session();
    assert_eq!(idle.property_value("frame-drop-count"), None);
    let idle_resp = idle.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("get_property"), Value::from("frame-drop-count")],
            request_id: Some(11),
        },
    );
    assert_eq!(idle_resp.response.error, "property unavailable");

    let (_temp, playing) = session_with_sar_video();
    let video = {
        let core = playing.core.lock().expect("session core poisoned");
        core.video.clone().expect("video")
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !video.shared().is_eof() {
        assert!(
            Instant::now() < deadline,
            "video decoder が EOF へ達すること"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        playing.property_value("frame-drop-count"),
        Some(Value::from(0))
    );
    // 末尾時刻へ進めて先行フレームをドロップさせる。
    let _ = video.shared().take_due_frame(1.0);
    let dropped = video.shared().dropped_frames();
    assert!(dropped > 0, "先行フレームがドロップ加算されること");
    let resp = playing.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("get_property"), Value::from("frame-drop-count")],
            request_id: Some(12),
        },
    );
    assert_eq!(resp.response.error, "success");
    assert_eq!(resp.response.data, Some(serde_json::json!(dropped)));

    // observe_property 購読者にも frame-drop-count の変化通知が届くこと
    let mut rx = playing.subscribe();
    let obs = playing.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(91),
                Value::from("frame-drop-count"),
            ],
            request_id: Some(13),
        },
    );
    assert_eq!(obs.response.error, "success");
    assert!(obs.events.iter().any(|ev| match ev {
        SessionEvent::Targeted { value, .. } => {
            value["event"] == "property-change"
                && value["name"] == "frame-drop-count"
                && value["data"] == serde_json::json!(dropped)
        }
        _ => false,
    }));
    playing.emit_time_position_if_changed();
    let mut observed_drop = false;
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            if value["event"] == "property-change"
                && value["name"] == "frame-drop-count"
                && value["data"] == serde_json::json!(dropped)
            {
                observed_drop = true;
            }
        }
    }
    assert!(
        observed_drop,
        "emit_time_position_if_changed が frame-drop-count の変化を observer へ通知すること"
    );
    playing.stop_current_playback(false);
}

#[test]
fn v41_tel_002_video_params_pixelformat_reflects_actual_frame_format() {
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (_temp, playing) = session_with_sar_video();
    let video = {
        let core = playing.core.lock().expect("session core poisoned");
        core.video.clone().expect("video")
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !video.shared().is_eof() {
        assert!(
            Instant::now() < deadline,
            "video decoder が EOF へ達すること"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        playing.property_value("video-params").unwrap()["pixelformat"],
        "yuv420p"
    );
    let mut rx = playing.subscribe();
    for (id, prop) in [(92, "video-params"), (93, "video-out-params")] {
        let obs = playing.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(id),
                    Value::from(prop),
                ],
                request_id: Some(id),
            },
        );
        assert_eq!(obs.response.error, "success");
    }
    playing.emit_time_position_if_changed();
    while rx.try_recv().is_ok() {}

    let p010_frame = crate::model::TimedYuv420Frame::new(
        0.5,
        crate::model::Yuv420Frame::new_semi_planar(
            4,
            4,
            10,
            1,
            1,
            true,
            vec![0u8; 4 * 4 * 2],
            vec![0u8; 4 * 2 * 2],
        ),
    );
    video.shared().present_step_frame(p010_frame);
    for property in ["video-params", "video-out-params"] {
        let value = playing.property_value(property).expect(property);
        assert_eq!(value["pixelformat"], "p010le", "{property}: {value}");
    }
    playing.emit_time_position_if_changed();
    let mut notified_props = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            if value["event"] == "property-change" && value["data"]["pixelformat"] == "p010le" {
                if let Some(name) = value["name"].as_str() {
                    notified_props.push(name.to_string());
                }
            }
        }
    }
    assert!(
        notified_props.contains(&"video-params".to_string())
            && notified_props.contains(&"video-out-params".to_string()),
        "pixelformat 更新時に video-params / video-out-params が再通知されること: {notified_props:?}"
    );

    let nv12_frame = crate::model::Yuv420Frame::new_semi_planar(
        4,
        4,
        8,
        1,
        1,
        false,
        vec![0u8; 16],
        vec![0u8; 8],
    );
    assert_eq!(nv12_frame.pixel_format_name(), "nv12");
    let yuv10_frame = crate::model::Yuv420Frame::new_planar(
        4,
        4,
        10,
        1,
        1,
        false,
        vec![0u8; 32],
        vec![0u8; 8],
        vec![0u8; 8],
    );
    assert_eq!(yuv10_frame.pixel_format_name(), "yuv420p10le");

    playing.stop_current_playback(false);
}

#[test]
fn v42_pace_004_frame_step_uses_presented_pts_across_interpolated_pacing_lead() {
    let interval = 1.0 / 60.0;
    let make_frame = |pts: f64| {
        crate::model::TimedYuv420Frame::new(
            pts,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        )
    };

    // 1.0x: 確定音声位置 1.000s に対し、内挿ペーシング位置 1.010s で 1.0167s が提示済み
    let shared = crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
        crate::model::VideoParams {
            width: 2,
            height: 2,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        crate::hdr::VideoColorMetadata::default(),
        1024,
    );
    for pts in [
        1.0,
        1.0 + interval,
        1.0 + interval * 2.0,
        1.0 + interval * 3.0,
    ] {
        shared.push_test_frame_for_pacing(make_frame(pts));
    }
    // 先行 VBlank で 1.000s を表示した後、内挿ペーシング位置 1.010s で 1.0167s が提示済み
    let _ = shared.take_due_frame(1.000).expect("1.0x initial");
    let presented = shared.take_due_frame(1.010).expect("1.0x presented");
    assert!((presented.pts_seconds - (1.0 + interval)).abs() < 1e-6);
    assert_eq!(shared.presented_pts_seconds(), Some(presented.pts_seconds));

    let fwd_target = compute_frame_step_target(
        1,
        1.0,
        interval,
        1.0,
        shared.presented_pts_seconds(),
        || shared.latest_pts_at_or_before(1.0, interval * 0.5),
    );
    assert!((fwd_target - (1.0 + interval * 2.0)).abs() < 1e-6);
    // キュー先頭 (1.0333s) から O(1) で直接取り出せること（シーク退避・ゼロコピー解除しない）
    let stepped = shared
        .take_forward_step_frame(fwd_target)
        .expect("queue fast-path hit at 1.0x");
    assert!((stepped.pts_seconds - (1.0 + interval * 2.0)).abs() < 1e-6);

    let bwd_target =
        compute_frame_step_target(-1, 1.0, interval, 1.0, Some(1.0 + interval), || {
            shared.latest_pts_at_or_before(1.0, interval * 0.5)
        });
    assert!((bwd_target - 1.0).abs() < 1e-6);

    // 2.0x: 確定音声位置 1.000s に対し、内挿 1.030s で 1.0333s が提示済み
    let shared_2x = crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
        crate::model::VideoParams {
            width: 2,
            height: 2,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        crate::hdr::VideoColorMetadata::default(),
        1024,
    );
    for k in 0..=4 {
        shared_2x.push_test_frame_for_pacing(make_frame(1.0 + interval * k as f64));
    }
    let _ = shared_2x.take_due_frame(1.000).expect("2.0x f0");
    let _ = shared_2x.take_due_frame(1.015).expect("2.0x f1");
    let presented_2x = shared_2x.take_due_frame(1.030).expect("2.0x presented");
    assert!((presented_2x.pts_seconds - (1.0 + interval * 2.0)).abs() < 1e-6);

    let fwd_2x = compute_frame_step_target(
        1,
        1.0,
        interval,
        2.0,
        shared_2x.presented_pts_seconds(),
        || shared_2x.latest_pts_at_or_before(1.0, interval * 0.5),
    );
    assert!((fwd_2x - (1.0 + interval * 3.0)).abs() < 1e-6);
    let stepped_2x = shared_2x
        .take_forward_step_frame(fwd_2x)
        .expect("queue fast-path hit at 2.0x");
    assert!((stepped_2x.pts_seconds - (1.0 + interval * 3.0)).abs() < 1e-6);

    let bwd_2x = compute_frame_step_target(
        -1,
        1.0,
        interval,
        2.0,
        shared_2x.presented_pts_seconds(),
        || shared_2x.latest_pts_at_or_before(1.0, interval * 0.5),
    );
    assert!((bwd_2x - (1.0 + interval)).abs() < 1e-6);

    // 未提示（ヘッドレス）や有効範囲外の古い提示値では音声位置基準へフォールバックすること
    let headless_fwd = compute_frame_step_target(1, 1.0, interval, 1.0, None, || None);
    assert!((headless_fwd - (1.0 + interval)).abs() < 1e-6);
    let stale_fwd = compute_frame_step_target(1, 5.0, interval, 1.0, Some(1.0), || None);
    assert!((stale_fwd - (5.0 + interval)).abs() < 1e-6);
}

#[test]
fn parse_ipc_stream_manifest_accepts_optional_metadata_hints_and_masks_failure_diagnostics() {
    let manifest_with_hints = serde_json::json!({
        "video": {
            "url": "https://rr1---sn-test.googlevideo.com/videoplayback?expire=9999999999&sig=SECRET",
            "headers": {"User-Agent": "Mozilla/5.0"},
            "ext": "mp4",
            "protocol": "https",
            "codec": "av01.0.08M.08",
            "width": 1920,
            "height": 1080,
            "fps": 60.0
        },
        "audio": {
            "url": "https://rr1---sn-test.googlevideo.com/videoplayback?itag=251",
            "headers": {},
            "ext": "webm",
            "protocol": "https"
        },
        "duration_seconds": 120.5,
        "subtitles": [],
        "title": "Hint Test"
    });
    let parsed = parse_ipc_stream_manifest(&manifest_with_hints).expect("hints parsed");
    let video = parsed.video.expect("video present");
    assert_eq!(video.extension, "mp4");
    assert_eq!(video.protocol, "https");
    assert_eq!(video.codec, "av01.0.08M.08");
    assert_eq!(video.width, Some(1920));
    assert_eq!(video.height, Some(1080));
    assert_eq!(video.fps, Some(60.0));

    // 既存クライアント互換: ヒント省略でも受理
    let minimal = serde_json::json!({
        "video": {"url": "https://example.com/v.mp4", "headers": {}}
    });
    let parsed_min = parse_ipc_stream_manifest(&minimal).expect("minimal parsed");
    assert_eq!(parsed_min.video.expect("video").height, None);

    // 診断ログは署名クエリや token を伏せ字にし、終端印を同時生成する
    let diags = manifest_failure_diagnostics(
        "HTTP 403 Forbidden https://rr1---sn-test.googlevideo.com/videoplayback?expire=1&sig=SUPERSECRET&po_token=TOK123",
    );
    assert_eq!(diags.len(), 2);
    assert!(diags[0].text.starts_with("ERROR: load-manifest failed:"));
    assert!(!diags[0].text.contains("SUPERSECRET"));
    assert!(!diags[0].text.contains("TOK123"));
    assert!(diags[0].text.contains("?<redacted>"));
    assert_eq!(diags[1].text, "youtube-dl failed\n");
}

#[test]
fn change_list_ytdl_raw_options_supports_append_set_and_clr() {
    let mut ytdl_options = YtdlOptions::default();
    ytdl_options
        .raw_options
        .push("extractor-args=youtube:po_token=INITIAL".to_string());
    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        ytdl_options,
    );

    let r_set = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("change-list"),
                Value::from("ytdl-raw-options"),
                Value::from("set"),
                Value::from("extractor-args=youtube:po_token=UPDATED"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(r_set.response.error, "success");
    assert_eq!(
        session.current_ytdl_options().0.raw_options,
        vec!["extractor-args=youtube:po_token=UPDATED".to_string()]
    );

    let r_append = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("change-list"),
                Value::from("ytdl-raw-options"),
                Value::from("append"),
                Value::from("cookies-from-browser=firefox"),
            ],
            request_id: Some(2),
        },
    );
    assert_eq!(r_append.response.error, "success");
    assert_eq!(session.current_ytdl_options().0.raw_options.len(), 2);

    let r_clr = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("change-list"),
                Value::from("ytdl-raw-options"),
                Value::from("clr"),
                Value::from(""),
            ],
            request_id: Some(3),
        },
    );
    assert_eq!(r_clr.response.error, "success");
    assert!(session.current_ytdl_options().0.raw_options.is_empty());
}

#[tokio::test]
async fn rapid_20_consecutive_switches_keep_teardown_bounded_and_clean() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let spec = session.sink.spec();
    for i in 0..20_u64 {
        let track = AudioTrack {
            spec,
            samples: vec![0.1; 4800],
            duration: 0.05,
            title: format!("clip-{i}"),
        };
        let (_, generation) =
            session.stop_current_playback_for_load(&format!("https://example.com/v{i}.mp4"));
        session.finish_load(generation, track, 0.0);
    }
    // quit で最終停止・全スレッド回収が完了すること
    let quit = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("quit")],
            request_id: Some(99),
        },
    );
    assert_eq!(quit.response.error, "success");
    assert!(quit.shutdown);
    assert!(session
        .previous_teardown
        .lock()
        .expect("teardown lock")
        .is_none());
}

#[test]
fn handle_load_manifest_validates_start_option_and_rejects_invalid_values() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let bad_neg = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("load-manifest"),
                serde_json::json!({"video":{"url":"https://example.com/a.mp4","headers":{}}}),
                Value::from("replace"),
                serde_json::json!({"start": "-5"}),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(bad_neg.response.error, "invalid parameter");

    let bad_mode = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("load-manifest"),
                serde_json::json!({"video":{"url":"https://example.com/a.mp4","headers":{}}}),
                Value::from("append"),
            ],
            request_id: Some(11),
        },
    );
    assert_eq!(bad_mode.response.error, "invalid parameter");
}

#[test]
fn load_manifest_preserves_source_url_for_mid_playback_403_retry() {
    let ytdl_options = YtdlOptions {
        enabled: true,
        ..YtdlOptions::default()
    };
    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        ytdl_options,
    );
    let manifest_val = serde_json::json!({
        "video": {"url": "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137", "headers": {}},
        "source_url": "https://www.youtube.com/watch?v=aqz-KE-bpKQ"
    });
    let manifest = parse_ipc_stream_manifest(&manifest_val).expect("source_url accepted");
    assert_eq!(
        manifest.original_url,
        "https://www.youtube.com/watch?v=aqz-KE-bpKQ"
    );

    let (_, generation) = session.stop_current_playback_for_load("load-manifest");
    let spec = crate::model::AudioSpec::null_default();
    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 10.0));
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 10.0,
        title: "stream".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    {
        let mut core = session.core.lock().expect("core lock");
        assert_eq!(core.generation, generation);
        if should_resolve_with_ytdl(&manifest.original_url, session.ytdl_options.enabled) {
            core.source_url = Some(manifest.original_url.clone());
        }
        core.playback = Some(playback);
        core.duration = Some(10.0);
    }
    // 再生途中の HTTP 403 ストリームエラーを注入し、RetryFailedStream が発火することを検証する。
    buffer.set_error("HTTP error 403 Forbidden".to_string());
    let action = session
        .step_position_notifier()
        .expect("retry action expected");
    match action {
        PositionNotifierAction::RetryFailedStream { url, .. } => {
            assert_eq!(url, "https://www.youtube.com/watch?v=aqz-KE-bpKQ");
        }
        _ => panic!("expected RetryFailedStream"),
    }

    // 不正な制御文字入り source_url は拒否されること
    let bad_source = serde_json::json!({
        "video": {"url": "https://example.com/a.mp4", "headers": {}},
        "source_url": "https://www.youtube.com/watch?v=abc\r\nInjected"
    });
    assert!(parse_ipc_stream_manifest(&bad_source).is_err());
}

#[test]
fn finish_media_load_without_audio_releases_idle_sink_stream() {
    struct CountingIdleSink {
        inner: NullAudioSink,
        release_calls: AtomicUsize,
    }
    impl AudioSink for CountingIdleSink {
        fn spec(&self) -> crate::model::AudioSpec {
            self.inner.spec()
        }
        fn start(
            &self,
            playback: Arc<PlaybackShared>,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            self.inner.start(playback, on_eof)
        }
        fn release_idle_stream(&self) {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
        }
    }
    let sink = Arc::new(CountingIdleSink {
        inner: NullAudioSink::new(),
        release_calls: AtomicUsize::new(0),
    });
    let session = PlayerSession::new(sink.clone(), true, 100.0, 1.0, "auto".to_string());
    let spec = session.sink.spec();
    let (_, generation) = session.stop_current_playback_for_load("https://example.com/v1.mp4");
    let track = AudioTrack {
        spec,
        samples: vec![0.0_f32; 4800],
        duration: 0.05,
        title: "v1".to_string(),
    };
    session.finish_load(generation, track, 0.0);
    assert_eq!(sink.release_calls.load(Ordering::SeqCst), 0);

    // 次動画へ音声なしで遷移した際に release_idle_stream() が呼ばれること
    let (_, next_gen) = session.stop_current_playback_for_load("https://example.com/v2.mp4");
    session.finish_media_load(
        next_gen,
        LoadedMedia {
            audio_track: None,
            streaming_audio: None,
            video: None,
            duration: 10.0,
            is_live: false,
            live_pts_anchor: None,
            demux_reconnect: None,
            title: "silent-video".to_string(),
            subtitles: Vec::new(),
            resolved_manifest: None,
        },
        0.0,
        false,
        Vec::new(),
    );
    assert_eq!(sink.release_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn p11_input_001_toggle_pause_and_ui_window_notifications_reach_observers() {
    let session = session();
    let mut rx = session.subscribe();
    for (id, prop) in [(1_u64, "pause"), (2, "ontop"), (3, "fullscreen")] {
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(id),
                    Value::from(prop),
                ],
                request_id: Some(id),
            },
        );
        assert_eq!(outcome.response.error, "success", "{prop}");
    }

    // 右クリック TogglePause 入力イベントで pause が反転し、observe_property 購読者へ通知されること
    assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::TogglePause);
    session.process_window_input_events();
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    assert!(
        session.window_link.overlay_snapshot().pause,
        "TogglePause で overlay_snapshot().pause が true へ同期されること"
    );
    let mut received = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            received.push(value);
        }
    }
    assert!(
        received.iter().any(|v| {
            v.get("name").and_then(Value::as_str) == Some("pause")
                && v.get("data") == Some(&Value::Bool(true))
        }),
        "TogglePause で pause=true が observer へ通知されること: {received:?}"
    );

    // もう 1 回 TogglePause で false へ戻る
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::TogglePause);
    session.process_window_input_events();
    assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));

    // 窓 UI 起点の ontop / fullscreen 切替が observer へ通知されること
    session.window_link().set_ontop_from_ui(false);
    session.window_link().set_fullscreen_from_ui(true);
    session.emit_window_notifications();
    let mut ui_events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            ui_events.push(value);
        }
    }
    assert!(
        ui_events.iter().any(|v| {
            v.get("name").and_then(Value::as_str) == Some("ontop")
                && v.get("data") == Some(&Value::Bool(false))
        }),
        "set_ontop_from_ui が observer へ通知されること: {ui_events:?}"
    );
    assert!(
        ui_events.iter().any(|v| {
            v.get("name").and_then(Value::as_str) == Some("fullscreen")
                && v.get("data") == Some(&Value::Bool(true))
        }),
        "set_fullscreen_from_ui が observer へ通知されること: {ui_events:?}"
    );
}

#[test]
fn observable_property_all_roundtrip_and_uniqueness() {
    use std::collections::HashSet;

    let session = session();
    let mut seen_variants = HashSet::new();
    let mut seen_names = HashSet::new();
    for &prop in ObservableProperty::ALL {
        assert!(
            seen_variants.insert(prop),
            "ObservableProperty::ALL に重複バリアントがある: {prop:?}"
        );
        let name = prop.as_str();
        assert!(
            seen_names.insert(name),
            "ObservableProperty::as_str に重複名がある: {name}"
        );
        assert_eq!(
            ObservableProperty::from_name(name),
            Some(prop),
            "from_name(as_str()) が往復一致すること: {prop:?} ({name})"
        );
        assert_eq!(
            prop.read_value(&session),
            session.property_value(name),
            "read_value と property_value が一致すること: {name}"
        );
    }
    assert_eq!(seen_variants.len(), ObservableProperty::ALL.len());
    assert_eq!(seen_names.len(), ObservableProperty::ALL.len());
    assert_eq!(ObservableProperty::from_name("unknown-property"), None);
}

#[test]
fn video_codec_emits_property_change_on_load_and_codec_switch() {
    fn generate_video_with_encoder(path: &Path, encoder: &str, extra_args: &[&str]) {
        let output = std::process::Command::new(ffmpeg_executable())
            .args(["-hide_banner", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=10:duration=0.2",
                "-vf",
                "format=yuv420p",
                "-c:v",
                encoder,
            ])
            .args(extra_args)
            .arg(path)
            .output()
            .expect("ffmpeg を起動できること");
        assert!(
            output.status.success(),
            "ffmpeg ({encoder}) failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn drain_video_codec_events(rx: &mut broadcast::Receiver<SessionEvent>) -> Vec<Value> {
        let mut values = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SessionEvent::Targeted {
                client_id: 1,
                value: Value::Object(map),
            } = ev
            {
                if map.get("event").and_then(Value::as_str) == Some("property-change")
                    && map.get("name").and_then(Value::as_str) == Some("video-codec")
                {
                    if let Some(data) = map.get("data") {
                        values.push(data.clone());
                    }
                }
            }
        }
        values
    }

    let temp = tempfile::tempdir().unwrap();
    let av1_path = temp.path().join("sample_av1.mkv");
    let vp9_path = temp.path().join("sample_vp9.mkv");
    generate_video_with_encoder(&av1_path, "libaom-av1", &["-cpu-used", "8"]);
    generate_video_with_encoder(
        &vp9_path,
        "libvpx-vp9",
        &["-deadline", "realtime", "-cpu-used", "8"],
    );

    let session = session();
    let mut rx = session.subscribe();
    let observe = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(91),
                Value::from("video-codec"),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(observe.response.error, "success");
    // 未ロード時は None のため初期イベントは送出されない
    assert!(observe.events.is_empty());

    let av1_video = Arc::new(crate::ffmpeg::VideoPlaybackHandle::start(&av1_path, 0.0).unwrap());
    let av1_media = LoadedMedia {
        audio_track: None,
        streaming_audio: None,
        video: Some(av1_video),
        duration: 0.2,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "av1-clip".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, av1_media, 0.0, false, Vec::new());
    let first_events = drain_video_codec_events(&mut rx);
    assert_eq!(first_events, vec![Value::String("av1".to_string())]);

    let vp9_video = Arc::new(crate::ffmpeg::VideoPlaybackHandle::start(&vp9_path, 0.0).unwrap());
    let vp9_media = LoadedMedia {
        audio_track: None,
        streaming_audio: None,
        video: Some(vp9_video),
        duration: 0.2,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "vp9-clip".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, vp9_media, 0.0, false, Vec::new());
    let second_events = drain_video_codec_events(&mut rx);
    assert_eq!(second_events, vec![Value::String("vp9".to_string())]);

    session.stop_current_playback(false);
}

#[test]
fn live_session_normalizes_nonzero_start_suppresses_seek_and_updates_anchor_master_clock() {
    let session = session();
    let anchor = Arc::new(crate::demux::LivePtsAnchor::new(0.0));
    let track = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: vec![0.0; 48_000 * 2 * 2],
        duration: 0.0,
        title: "live-stream".to_string(),
    };
    let media = LoadedMedia {
        audio_track: Some(track),
        streaming_audio: None,
        video: None,
        duration: 0.0,
        is_live: true,
        live_pts_anchor: Some(Arc::clone(&anchor)),
        demux_reconnect: None,
        title: "live-stream".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };

    // 画質変更・403 再解決等で start = 45.0 が渡されてもライブは 0.0 起点へ正規化される
    session.finish_media_load(0, media, 45.0, false, Vec::new());
    let initial_pos = session
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    assert!(
        initial_pos < 1.0,
        "ライブの開始位置が 0.0 基準へ正規化されること: {initial_pos}"
    );

    // ライブ中の seek コマンドは demuxer.seek を発行せず早期リターンし、再生位置もエラーも破壊しない
    let seek_outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("seek"),
                Value::from(30.0),
                Value::from("absolute"),
            ],
            request_id: Some(101),
        },
    );
    assert_eq!(seek_outcome.response.error, "success");
    assert!(seek_outcome.events.is_empty());

    // 音声クロック進行時に step_position_notifier 経由で LivePtsAnchor.master_seconds が更新される
    {
        let core = session.core.lock().expect("session core poisoned");
        let playback = core.playback.as_ref().expect("playback");
        playback.clock.advance(48_000);
    }
    session.emit_time_position_if_changed();
    assert!(
        (anchor.master_seconds() - 1.0).abs() < 0.05,
        "step_position_notifier で LivePtsAnchor.master_seconds が更新されること: {}",
        anchor.master_seconds()
    );

    // ライブ配信中に A-B ループが設定されて position >= b に達しても
    // step_position_notifier は LoopSeek を返さず、time-pos 通知が継続する
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.ab_loop_a = Some(0.2);
        core.ab_loop_b = Some(0.5);
        let playback = core.playback.as_ref().expect("playback");
        playback.clock.advance(48_000);
    }
    assert!(
        session.step_position_notifier().is_none(),
        "ライブ配信では A-B ループの LoopSeek アクションを発火しないこと"
    );
    assert!(
        !session.loop_seek_if_still_valid(0.2, 0.5, 0, 0),
        "ライブ配信では loop_seek_if_still_valid も false を返すこと"
    );
    let updated_pos = session
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    assert!(
        (updated_pos - 2.0).abs() < 0.05,
        "A-B ループ設定下でもライブの time-pos 通知が継続すること: {updated_pos}"
    );
}

#[test]
fn live_video_only_finish_media_load_normalizes_window_link_fallback_clock() {
    let session = session();
    let media = LoadedMedia {
        audio_track: None,
        streaming_audio: None,
        video: None,
        duration: 0.0,
        is_live: true,
        live_pts_anchor: Some(Arc::new(crate::demux::LivePtsAnchor::new(0.0))),
        demux_reconnect: None,
        title: "video-only-live".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };

    // 音声なしライブの再ロードで start = 45.0 が渡されても window_link の fallback_clock は 0.0 基準になる
    session.finish_media_load(0, media, 45.0, false, Vec::new());
    let fallback = session.window_link.fallback_seconds();
    assert!(
        fallback < 1.0,
        "window_link.fallback_seconds() が 0.0 基準へ正規化されること: {fallback}"
    );
}

#[test]
fn issue_428_initial_sid_defaults_to_no_and_configure_sid_applies_override() {
    let session = session();
    assert_eq!(
        session.property_value("sid"),
        Some(Value::String("no".to_string())),
        "PlayerSession の初期 sid は \"no\" であること"
    );

    session.configure_sid(SidSelection::Auto);
    assert_eq!(
        session.property_value("sid"),
        Some(Value::String("auto".to_string()))
    );

    session.configure_sid(SidSelection::Track(2));
    assert_eq!(session.property_value("sid"), Some(serde_json::json!(2)));

    // 初回 load-manifest（source_url == None）では起動時 CLI の sid を保持すること
    session.stop_current_playback_for_load_and_start("load-manifest", true);
    assert_eq!(
        session.core.lock().expect("session core poisoned").sid,
        SidSelection::Track(2),
        "初回ロードでは起動時 sid を保持すること"
    );

    // 2 本目の load-manifest（source_url == Some）では SidSelection::No へリセットされること
    session.stop_current_playback_for_load_and_start("load-manifest", true);
    assert_eq!(
        session.core.lock().expect("session core poisoned").sid,
        SidSelection::No,
        "2 本目以降の切替では sid を No へリセットすること"
    );

    // 初回 loadfile でも起動時 sid を保持し、別 URL への切替で No へリセットされること
    let session2 = self::session();
    session2.configure_sid(SidSelection::Auto);
    session2.stop_current_playback_for_load("https://www.youtube.com/watch?v=first");
    assert_eq!(
        session2.core.lock().expect("session core poisoned").sid,
        SidSelection::Auto
    );
    session2.stop_current_playback_for_load("https://www.youtube.com/watch?v=second");
    assert_eq!(
        session2.core.lock().expect("session core poisoned").sid,
        SidSelection::No
    );
}

#[test]
fn issue_439_resolve_reloaded_sid_remaps_by_lang_and_automatic_with_fail_closed() {
    let make_track = |id: u64, language: &str, automatic: bool| {
        crate::subtitle::SubtitleTrack::new(
            id,
            crate::model::SubtitleStream {
                url: format!("https://example.test/{language}-{automatic}.vtt"),
                language: language.to_string(),
                extension: "vtt".to_string(),
                automatic,
                headers: Default::default(),
            },
        )
    };

    let previous = vec![
        make_track(1, "ja", false),
        make_track(2, "EN", false),
        make_track(3, "en", true),
    ];
    let reordered = vec![
        make_track(1, "fr", false),
        make_track(2, "ja", false),
        make_track(3, "en", false),
        make_track(4, "en", true),
    ];

    // 同一動画リロードで旧 ID 2 (EN manual) が新 ID 3 (en manual) へ移動しても言語+automatic で追従する
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::Track(2), &previous, &reordered),
        SidSelection::Track(3)
    );
    // 自動字幕 (旧 ID 3) も新 ID 4 へ正しく追従し、手動 en (ID 3) へ誤一致しない
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::Track(3), &previous, &reordered),
        SidSelection::Track(4)
    );

    // 新一覧に手動 en が消えて自動 en だけ残った場合、別言語や自動字幕へずらさず No へフェイルクローズする
    let auto_only = vec![make_track(1, "ja", false), make_track(2, "en", true)];
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::Track(2), &previous, &auto_only),
        SidSelection::No
    );

    // 初回ロード / respawn 起動直後（previous_tracks が空）では従来の ID 直接一致を維持し、存在しなければ No
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::Track(2), &[], &reordered),
        SidSelection::Track(2)
    );
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::Track(99), &[], &reordered),
        SidSelection::No
    );

    // Auto / No はそのまま維持される
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::Auto, &previous, &reordered),
        SidSelection::Auto
    );
    assert_eq!(
        lifecycle::resolve_reloaded_sid(SidSelection::No, &previous, &reordered),
        SidSelection::No
    );
}

#[test]
fn issue_439_finish_media_load_same_source_reload_remaps_sid_and_emits_property_changes() {
    let make_track = |id: u64, language: &str, automatic: bool| {
        crate::subtitle::SubtitleTrack::new(
            id,
            crate::model::SubtitleStream {
                url: format!("https://example.test/{language}-{automatic}.vtt"),
                language: language.to_string(),
                extension: "vtt".to_string(),
                automatic,
                headers: Default::default(),
            },
        )
    };
    let make_media = |subtitles: Vec<crate::subtitle::SubtitleTrack>| LoadedMedia {
        audio_track: None,
        streaming_audio: None,
        video: None,
        duration: 120.0,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "subtitle-reload-test".to_string(),
        subtitles,
        resolved_manifest: None,
    };

    let session = session();
    for (id, prop) in [(1, "track-list"), (2, "sid")] {
        let outcome = session.handle_command(
            9,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(id),
                    Value::from(prop),
                ],
                request_id: Some(id),
            },
        );
        assert_eq!(outcome.response.error, "success");
    }
    let mut receiver = session.subscribe();

    let url = "https://www.youtube.com/watch?v=sub439";
    let (_, gen1) = session.stop_current_playback_for_load(url);
    session.finish_media_load(
        gen1,
        make_media(vec![
            make_track(1, "ja", false),
            make_track(2, "en", false),
            make_track(3, "fr", false),
        ]),
        0.0,
        false,
        Vec::new(),
    );
    // ユーザー操作で ID 2 (en manual) を選択
    let set_sid = session.handle_command(
        9,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("sid"),
                Value::from(2),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(set_sid.response.error, "success");
    assert_eq!(session.property_value("sid"), Some(serde_json::json!(2)));
    while receiver.try_recv().is_ok() {}

    // 同一動画リロードで ja が消え、en が ID 1、fr が ID 2 になった状況を再現
    let (_, gen2) = session.stop_current_playback_for_load(url);
    session.finish_media_load(
        gen2,
        make_media(vec![make_track(1, "en", false), make_track(2, "fr", false)]),
        0.0,
        false,
        Vec::new(),
    );
    assert_eq!(
        session.core.lock().expect("session core poisoned").sid,
        SidSelection::Track(1),
        "同一動画リロードで en manual が新 ID 1 へ再照合されること"
    );
    assert_eq!(session.property_value("sid"), Some(serde_json::json!(1)));

    let mut observed_track_list = None;
    let mut observed_sid = None;
    while let Ok(event) = receiver.try_recv() {
        if let SessionEvent::Targeted {
            client_id: 9,
            value,
        } = event
        {
            if value["event"] == "property-change" {
                match value["name"].as_str() {
                    Some("track-list") => observed_track_list = Some(value["data"].clone()),
                    Some("sid") => observed_sid = Some(value["data"].clone()),
                    _ => {}
                }
            }
        }
    }
    assert_eq!(observed_sid, Some(serde_json::json!(1)));
    let track_list = observed_track_list.expect("track-list property-change が送出されること");
    let sub_tracks: Vec<(u64, &str, bool)> = track_list
        .as_array()
        .expect("track-list は配列であること")
        .iter()
        .filter(|item| item["type"] == "sub")
        .map(|item| {
            (
                item["id"].as_u64().unwrap(),
                item["lang"].as_str().unwrap(),
                item["selected"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(sub_tracks, vec![(1, "en", true), (2, "fr", false)]);

    // さらに再ロードで en manual が消滅し自動 en のみになった場合は No へフェイルクローズし通知される
    let (_, gen3) = session.stop_current_playback_for_load(url);
    session.finish_media_load(
        gen3,
        make_media(vec![make_track(1, "fr", false), make_track(2, "en", true)]),
        0.0,
        false,
        Vec::new(),
    );
    assert_eq!(
        session.core.lock().expect("session core poisoned").sid,
        SidSelection::No
    );
    let mut observed_sid_after_loss = None;
    while let Ok(event) = receiver.try_recv() {
        if let SessionEvent::Targeted {
            client_id: 9,
            value,
        } = event
        {
            if value["event"] == "property-change" && value["name"] == "sid" {
                observed_sid_after_loss = Some(value["data"].clone());
            }
        }
    }
    assert_eq!(observed_sid_after_loss, Some(serde_json::json!("no")));
}

fn generate_live_test_av_clip(path: &std::path::Path) {
    let output = std::process::Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1.5:size=32x32:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.5:sample_rate=48000",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn load_live_av_session_from_input(
    session: &Arc<PlayerSession>,
    input: crate::model::MediaInput,
) -> Arc<crate::demux::LivePtsAnchor> {
    let anchor = Arc::new(crate::demux::LivePtsAnchor::new(0.0));
    let opened = crate::demux::SharedPacketDemuxer::open_with_selection_and_live(
        input,
        None,
        256 * 1024,
        true,
        true,
        crate::demux::DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(Arc::clone(&anchor)),
            reconnect_signal: None,
        },
    )
    .expect("live demuxer open");
    let video_stream = opened.video.expect("video stream");
    let audio_stream = opened.audio.expect("audio stream");
    let video = Arc::new(
        crate::ffmpeg::VideoPlaybackHandle::start_shared(
            Arc::clone(&opened.demuxer),
            video_stream,
            0.0,
            crate::model::HwDecodeMode::No,
            256 * 1024,
            256 * 1024,
            None,
        )
        .expect("video handle"),
    );
    let streaming_audio = Arc::new(
        crate::decode::StreamingAudioDecodeHandle::start_shared(
            opened.demuxer,
            audio_stream,
            crate::model::AudioSpec::null_default(),
            0.0,
            0.0,
            None,
        )
        .expect("audio handle"),
    );
    let media = LoadedMedia {
        audio_track: None,
        streaming_audio: Some(streaming_audio),
        video: Some(video),
        duration: 0.0,
        is_live: true,
        live_pts_anchor: Some(Arc::clone(&anchor)),
        demux_reconnect: None,
        title: "live-av".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, media, 0.0, false, Vec::new());
    anchor
}

fn load_live_av_session(
    session: &Arc<PlayerSession>,
    clip_path: &std::path::Path,
) -> Arc<crate::demux::LivePtsAnchor> {
    load_live_av_session_from_input(session, crate::model::MediaInput::local(clip_path))
}

struct ToggleableClipHttpServer {
    url: String,
    fail_with_403: Arc<std::sync::atomic::AtomicBool>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    addr: std::net::SocketAddr,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ToggleableClipHttpServer {
    fn start(payload: Vec<u8>) -> Self {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let fail_with_403 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_clone = Arc::clone(&fail_with_403);
        let stop_clone = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_clone.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                if fail_clone.load(Ordering::Acquire) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload);
                }
                let _ = stream.flush();
            }
        });
        Self {
            url: format!("http://{addr}/live.mkv"),
            fail_with_403,
            stop,
            addr,
            join: Some(join),
        }
    }

    fn media_input(&self) -> crate::model::MediaInput {
        crate::model::MediaInput::remote(
            self.url.clone(),
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
        )
    }

    fn start_returning_403(&self) {
        self.fail_with_403.store(true, Ordering::Release);
    }
}

impl Drop for ToggleableClipHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[test]
fn jtl_04_is_live_propagates_on_load_and_resets_on_stop() {
    let session = session();
    let mut receiver = session.subscribe();
    let observe = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(14),
                Value::from("is-live"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(observe.response.error, "success");
    assert_eq!(session.property_value("is-live"), Some(Value::Bool(false)));
    assert!(!session.window_link.is_live());

    let media = LoadedMedia {
        audio_track: Some(test_audio_track(
            crate::model::AudioSpec::null_default(),
            1.0,
        )),
        streaming_audio: None,
        video: None,
        duration: 0.0,
        is_live: true,
        live_pts_anchor: Some(Arc::new(crate::demux::LivePtsAnchor::new(0.0))),
        demux_reconnect: None,
        title: "live-stream".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, media, 0.0, false, Vec::new());
    assert_eq!(session.property_value("is-live"), Some(Value::Bool(true)));
    assert!(session.window_link.is_live());

    let mut saw_live_true = false;
    while let Ok(event) = receiver.try_recv() {
        if let SessionEvent::Targeted {
            client_id: 1,
            value,
        } = event
        {
            if value["event"] == "property-change"
                && value["name"] == "is-live"
                && value["data"] == Value::Bool(true)
            {
                saw_live_true = true;
            }
        }
    }
    assert!(
        saw_live_true,
        "finish_media_load で is-live=true が通知されること"
    );

    session.stop_current_playback_matching(true, None, None, false);
    assert_eq!(session.property_value("is-live"), Some(Value::Bool(false)));
    assert!(!session.window_link.is_live());

    let mut saw_live_false = false;
    while let Ok(event) = receiver.try_recv() {
        if let SessionEvent::Targeted {
            client_id: 1,
            value,
        } = event
        {
            if value["event"] == "property-change"
                && value["name"] == "is-live"
                && value["data"] == Value::Bool(false)
            {
                saw_live_false = true;
            }
        }
    }
    assert!(
        saw_live_false,
        "stop_current_playback_matching で is-live=false がリセット通知されること"
    );
}

#[test]
fn jtl_05_jump_to_live_resumes_paused_live_stream_and_resyncs_anchor() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("live_av.mkv");
    generate_live_test_av_clip(&clip);

    let session = session();
    for (id, prop) in [(1, "pause"), (2, "eof-reached"), (3, "time-pos")] {
        let res = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(id),
                    Value::from(prop),
                ],
                request_id: Some(id),
            },
        );
        assert_eq!(res.response.error, "success");
    }

    let anchor = load_live_av_session(&session, &clip);

    // 一時停止 + EOF 状態にしてから jump-to-live を実行する
    let pause_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("pause"),
                Value::Bool(true),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(pause_res.response.error, "success");
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.eof_reached = true;
    }

    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(11),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));
    assert!(
        !session.window_link.overlay_snapshot().pause,
        "一時停止からの JumpToLive 再開で overlay_snapshot().pause が false へ同期されること"
    );
    assert_eq!(
        session.property_value("eof-reached"),
        Some(Value::Bool(false))
    );
    assert!(!session.window_link.playback_paused());

    let mut saw_pause_false = false;
    let mut saw_eof_false = false;
    for event in &outcome.events {
        if let SessionEvent::Targeted {
            client_id: 1,
            value,
        } = event
        {
            if value["event"] == "property-change" && value["name"] == "pause" {
                saw_pause_false |= value["data"] == Value::Bool(false);
            }
            if value["event"] == "property-change" && value["name"] == "eof-reached" {
                saw_eof_false |= value["data"] == Value::Bool(false);
            }
        }
    }
    assert!(
        saw_pause_false,
        "一時停止からの自動再開で pause=false が通知されること"
    );
    assert!(saw_eof_false, "eof-reached=false が通知されること");

    // デコーダが DemuxEvent::LiveJump を消費して共有 LivePtsAnchor を再同期すること
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while anchor.epoch() == 0 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(
        anchor.epoch() >= 1,
        "DemuxEvent::LiveJump で LivePtsAnchor エポックが進むこと"
    );

    session.stop_current_playback(true);
}

#[test]
fn jtl_06_window_input_jump_to_live_coalesces_duplicates_and_invokes_session() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("live_window_input.mkv");
    generate_live_test_av_clip(&clip);

    let session = session();
    // 重複する JumpToLive イベントは 1 件に集約されること
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::JumpToLive);
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::JumpToLive);
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::JumpToLive);
    let drained = session.window_link.drain_input_events();
    assert_eq!(drained, vec![crate::window::WindowInputEvent::JumpToLive]);

    // [JumpToLive, TogglePause, JumpToLive] では既存の JumpToLive を除去して末尾へ積み直し、
    // 最新の JumpToLive 意図が最終イベントになること
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::JumpToLive);
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::TogglePause);
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::JumpToLive);
    let ordered = session.window_link.drain_input_events();
    assert_eq!(
        ordered,
        vec![
            crate::window::WindowInputEvent::TogglePause,
            crate::window::WindowInputEvent::JumpToLive,
        ]
    );

    let anchor = load_live_av_session(&session, &clip);
    let pause_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("pause"),
                Value::Bool(true),
            ],
            request_id: Some(20),
        },
    );
    assert_eq!(pause_res.response.error, "success");

    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::JumpToLive);
    session.process_window_input_events();

    assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));
    assert!(
        !session.window_link.overlay_snapshot().pause,
        "一時停止からの JumpToLive 再開で overlay_snapshot().pause が false へ同期されること"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while anchor.epoch() == 0 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(anchor.epoch() >= 1);

    session.stop_current_playback(true);
}

#[test]
fn jtl_07_jump_to_live_is_noop_for_vod_and_unloaded_sessions() {
    // 1. 未ロード時は無害な no-op
    let unloaded = session();
    let res = unloaded.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(30),
        },
    );
    assert_eq!(res.response.error, "success");
    assert!(res.events.is_empty());

    // 2. VOD（is_live == false）かつ一時停止中は no-op で pause を変えない
    let vod = session();
    let media = LoadedMedia {
        audio_track: Some(test_audio_track(
            crate::model::AudioSpec::null_default(),
            2.0,
        )),
        streaming_audio: None,
        video: None,
        duration: 2.0,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "vod".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    vod.finish_media_load(0, media, 0.0, false, Vec::new());
    let _ = vod.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("pause"),
                Value::Bool(true),
            ],
            request_id: Some(31),
        },
    );

    let res = vod.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(32),
        },
    );
    assert_eq!(res.response.error, "success");
    assert!(res.events.is_empty());
    assert_eq!(vod.property_value("pause"), Some(Value::Bool(true)));
}

#[test]
fn jtl_08_jump_to_live_reopen_failure_falls_back_to_source_url_without_deadlock() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("live_fallback.mkv");
    generate_live_test_av_clip(&clip);
    let server = ToggleableClipHttpServer::start(std::fs::read(&clip).expect("read clip"));

    let ytdl_options = YtdlOptions {
        enabled: true,
        executable: "yt-dlp-nonexistent-for-jtl-08-test".to_string(),
        ..YtdlOptions::default()
    };
    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        ytdl_options,
    );
    let _ = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                Value::from(1),
                Value::from("pause"),
            ],
            request_id: Some(40),
        },
    );

    let _anchor = load_live_av_session_from_input(&session, server.media_input());
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string());
    }
    let _ = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("pause"),
                Value::Bool(true),
            ],
            request_id: Some(41),
        },
    );
    let before_gen = session
        .core
        .lock()
        .expect("session core poisoned")
        .generation;

    // 以降の再接続（reopen_input）へ 403 Forbidden を返してフォールバック経路へ誘導する
    server.start_returning_403();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let session_for_call = Arc::clone(&session);
    std::thread::spawn(move || {
        let outcome = session_for_call.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("jump-to-live")],
                request_id: Some(42),
            },
        );
        let _ = done_tx.send(outcome);
    });
    let outcome = done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("reopen 失敗フォールバックが playback_operation でデッドロックしないこと");

    assert_eq!(outcome.response.error, "success");
    assert_eq!(
        session.property_value("pause"),
        Some(Value::Bool(false)),
        "フォールバック再解決前に core.pause が false へ更新されること"
    );
    assert!(
        !session.window_link.is_live(),
        "フォールバックの stop_current_playback_matching で window_link.is_live がリセットされること"
    );
    assert!(
        session
            .core
            .lock()
            .expect("session core poisoned")
            .generation
            > before_gen,
        "フォールバックで stop_current_playback_matching と spawn_load が実行されること"
    );
    let saw_pause_false = outcome.events.iter().any(|event| {
        matches!(
            event,
            SessionEvent::Targeted {
                client_id: 1,
                value,
            } if value["event"] == "property-change"
                && value["name"] == "pause"
                && value["data"] == Value::Bool(false)
        )
    });
    assert!(
        saw_pause_false,
        "フォールバック時にも pause=false が通知されること"
    );
    session.stop_current_playback(true);
}

#[test]
fn jtl_09_jump_to_live_reopen_failure_without_fallback_restores_pipeline_and_returns_error() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("live_no_fallback.mkv");
    generate_live_test_av_clip(&clip);
    let server = ToggleableClipHttpServer::start(std::fs::read(&clip).expect("read clip"));

    let session = session();
    let _anchor = load_live_av_session_from_input(&session, server.media_input());
    let prev_video_gen = {
        let core = session.core.lock().expect("session core poisoned");
        core.video
            .as_ref()
            .expect("video handle")
            .shared()
            .decode_generation()
    };

    // source_url なし（フォールバック不可）で以降の reopen_input に 403 を返して失敗させる
    server.start_returning_403();

    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(50),
        },
    );
    assert_ne!(outcome.response.error, "success");

    let core = session.core.lock().expect("session core poisoned");
    assert!(
        !core.seek_in_progress,
        "失敗後も seek_in_progress が解除されること"
    );
    assert_eq!(
        core.video
            .as_ref()
            .expect("video handle")
            .shared()
            .decode_generation(),
        prev_video_gen,
        "フォールバック不可時は映像書き込み世代が直前世代へ復旧すること"
    );
    drop(core);
    session.stop_current_playback(true);
}

#[test]
fn jtl_11_split_dash_live_jump_parallel_commit_and_atomic_rollback_on_partial_failure() {
    let temp = tempfile::tempdir().unwrap();
    let video_clip = temp.path().join("split_video.mkv");
    let audio_clip = temp.path().join("split_audio.mkv");
    generate_live_test_av_clip(&video_clip);
    generate_live_test_av_clip(&audio_clip);
    let video_server = ToggleableClipHttpServer::start(std::fs::read(&video_clip).expect("read v"));
    let audio_server = ToggleableClipHttpServer::start(std::fs::read(&audio_clip).expect("read a"));

    let session = session();
    let anchor = Arc::new(crate::demux::LivePtsAnchor::new(0.0));
    let v_opened = crate::demux::SharedPacketDemuxer::open_with_selection_and_live(
        video_server.media_input(),
        None,
        256 * 1024,
        true,
        false,
        crate::demux::DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(Arc::clone(&anchor)),
            reconnect_signal: None,
        },
    )
    .expect("split video open");
    let a_opened = crate::demux::SharedPacketDemuxer::open_with_selection_and_live(
        audio_server.media_input(),
        None,
        256 * 1024,
        false,
        true,
        crate::demux::DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(Arc::clone(&anchor)),
            reconnect_signal: None,
        },
    )
    .expect("split audio open");
    let v_gen_arc = v_opened.demuxer.generation();
    let a_gen_arc = a_opened.demuxer.generation();

    let video = Arc::new(
        crate::ffmpeg::VideoPlaybackHandle::start_shared(
            v_opened.demuxer,
            v_opened.video.expect("v stream"),
            0.0,
            crate::model::HwDecodeMode::No,
            256 * 1024,
            256 * 1024,
            None,
        )
        .expect("v handle"),
    );
    let streaming_audio = Arc::new(
        crate::decode::StreamingAudioDecodeHandle::start_shared(
            a_opened.demuxer,
            a_opened.audio.expect("a stream"),
            crate::model::AudioSpec::null_default(),
            0.0,
            0.0,
            None,
        )
        .expect("a handle"),
    );
    let media = LoadedMedia {
        audio_track: None,
        streaming_audio: Some(streaming_audio),
        video: Some(Arc::clone(&video)),
        duration: 0.0,
        is_live: true,
        live_pts_anchor: Some(Arc::clone(&anchor)),
        demux_reconnect: None,
        title: "split-dash-live".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, media, 0.0, false, Vec::new());

    // 1. 双方成功時: 並列 2 相コミットで映像・音声の双方が世代 1 へ進みアンカーも 1 回だけ再同期する
    let ok_outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(60),
        },
    );
    assert_eq!(ok_outcome.response.error, "success");
    assert_eq!(v_gen_arc.load(Ordering::Acquire), 1);
    assert_eq!(a_gen_arc.load(Ordering::Acquire), 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while anchor.epoch() == 0 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(
        anchor.epoch(),
        1,
        "split DASH の 2 ストリーム間で同一 jump_id は 1 回だけエポックを進めること"
    );

    // 2. 片側失敗（音声のみ 403・映像は 200）かつフォールバック不可時:
    //    映像側の 2 相準備が自動ロールバックされ、映像だけ世代 2 へ進んだ A/V 分裂が起きないこと
    audio_server.start_returning_403();
    let fail_outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(61),
        },
    );
    assert_ne!(fail_outcome.response.error, "success");
    assert_eq!(
        v_gen_arc.load(Ordering::Acquire),
        1,
        "片側失敗時は映像デマクサもロールバックされ世代が進まないこと"
    );
    assert_eq!(a_gen_arc.load(Ordering::Acquire), 1);
    assert_eq!(
        video.shared().decode_generation(),
        1,
        "映像書き込み世代も直前の世代 1 へ復旧すること"
    );

    session.stop_current_playback(true);
}

#[test]
fn jtl_13_live_frame_step_and_jump_to_live_keep_frame_cache_disabled_for_zero_copy() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("live_frame_cache.mkv");
    generate_live_test_av_clip(&clip);

    let session = session();
    let _anchor = load_live_av_session(&session, &clip);
    let video_shared = {
        let core = session.core.lock().expect("session core poisoned");
        core.video.as_ref().expect("video").shared()
    };
    assert!(!video_shared.is_frame_cache_enabled());

    // ライブ中の逆コマ送りでは frame_cache_enabled を true へ上げないこと
    let step_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-back-step")],
            request_id: Some(70),
        },
    );
    assert_eq!(step_res.response.error, "success");
    assert!(
        !video_shared.is_frame_cache_enabled(),
        "シーク不可のライブ配信では frame_step で frame_cache_enabled を有効化しないこと"
    );

    // 何らかの経路で true になっていた場合も jump-to-live で必ず false へ戻ること
    video_shared.set_frame_cache_enabled(true);
    let jump_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(71),
        },
    );
    assert_eq!(jump_res.response.error, "success");
    assert!(
        !video_shared.is_frame_cache_enabled(),
        "jump-to-live 後に frame_cache_enabled が false へ戻ること"
    );
    session.stop_current_playback(true);
}

#[test]
fn issue_454_mute_property_and_window_input_events_sync_snapshot_and_observers() {
    let session = session();
    let mut rx = session.subscribe();
    for (id, prop) in [
        (1, "mute"),
        (2, "volume"),
        (3, "time-pos"),
        (4, "speed"),
        (5, "sid"),
    ] {
        let obs = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    serde_json::json!(id),
                    Value::from(prop),
                ],
                request_id: Some(id),
            },
        );
        assert_eq!(obs.response.error, "success");
    }

    // メディアロード（duration = 60.0）
    let media = LoadedMedia {
        audio_track: Some(test_audio_track(
            crate::model::AudioSpec::null_default(),
            60.0,
        )),
        streaming_audio: None,
        video: None,
        duration: 60.0,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "overlay-test".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, media, 0.0, false, Vec::new());

    // 1) set_property("mute", "yes") -> mute=true かつ volume 保持
    let mute_yes = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("mute"),
                Value::from("yes"),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(mute_yes.response.error, "success");
    assert_eq!(session.property_value("mute"), Some(Value::Bool(true)));
    assert!(session.window_link.overlay_snapshot().mute);
    let pb = session
        .core
        .lock()
        .expect("core")
        .playback
        .clone()
        .expect("playback");
    assert!(pb.control().muted);
    assert_eq!(pb.control().volume, 100.0);

    // 2) WindowInputEvent::SetVolume(45.0) はミュート中なら自動解除し volume=45.0 & mute=false を通知
    while rx.try_recv().is_ok() {}
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::SetVolume(45.0));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(45.0))
    );
    assert_eq!(session.property_value("mute"), Some(Value::Bool(false)));
    assert!(!pb.control().muted);
    assert_eq!(pb.control().volume, 45.0);
    let snap = session.window_link.overlay_snapshot();
    assert_eq!(snap.volume, 45.0);
    assert!(!snap.mute);

    let mut seen_vol = false;
    let mut seen_mute = false;
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            if value.get("name") == Some(&Value::from("volume"))
                && value.get("data") == Some(&serde_json::json!(45.0))
            {
                seen_vol = true;
            }
            if value.get("name") == Some(&Value::from("mute"))
                && value.get("data") == Some(&Value::Bool(false))
            {
                seen_mute = true;
            }
        }
    }
    assert!(seen_vol, "SetVolume が volume observer へ通知されること");
    assert!(
        seen_mute,
        "ミュート中の SetVolume(>0) が mute=false を通知すること"
    );

    // 3) WindowInputEvent::ToggleMute -> mute=true かつ volume=45.0 を保持
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::ToggleMute);
    session.process_window_input_events();
    assert_eq!(session.property_value("mute"), Some(Value::Bool(true)));
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(45.0))
    );
    assert!(pb.control().muted);
    assert_eq!(pb.control().volume, 45.0);

    // 4) WindowInputEvent::SeekAbsolute(25.0) -> シークが適用されること
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::SeekAbsolute(25.0));
    session.process_window_input_events();
    let pos = session
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    assert!(
        (pos - 25.0).abs() < 1.0,
        "SeekAbsolute(25.0) が反映されること: {pos}"
    );

    // 5) WindowInputEvent::SetSpeed(1.5) -> speed=1.5 が反映されスナップショットも更新
    session
        .window_link
        .push_input_event(crate::window::WindowInputEvent::SetSpeed(1.5));
    session.process_window_input_events();
    assert_eq!(
        session.property_value("speed"),
        Some(serde_json::json!(1.5))
    );
    assert_eq!(session.window_link.overlay_snapshot().speed, 1.5);

    session.stop_current_playback(true);
}

#[test]
fn i474_p3_01_non_403_demux_error_retries_once_without_preconsuming_in_step_position_notifier() {
    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::default()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        YtdlOptions {
            enabled: true,
            ..YtdlOptions::default()
        },
    );
    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(
        crate::model::AudioSpec::null_default(),
        1.0,
    ));
    let track = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: Vec::new(),
        duration: 120.0,
        title: "stream".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        42.5,
        Arc::clone(&buffer),
    );
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=test474".to_string());
        core.playback = Some(playback);
        core.duration = Some(120.0);
        core.stream_retry_used = false;
    }

    // 非 403 の Demux エラーでも 1 回目の再解決対象となる
    buffer.set_error("connection reset by peer".to_string());
    match session.step_position_notifier() {
        Some(PositionNotifierAction::RetryFailedStream {
            url,
            position,
            failure,
            ..
        }) => {
            assert_eq!(url, "https://www.youtube.com/watch?v=test474");
            assert!((position - 42.5).abs() < 0.1);
            assert_eq!(failure.source, "audio");
            assert_eq!(failure.stage, StreamErrorStage::Demux);
        }
        other => panic!("expected RetryFailedStream, got {}", other.is_some()),
    }
    // step_position_notifier は stream_retry_used を先行消費しない
    assert!(
        !session
            .core
            .lock()
            .expect("session core poisoned")
            .stream_retry_used,
        "step_position_notifier must not pre-consume stream_retry_used"
    );

    // ライブ配信中の RetryFailedStream は position = 0.0 を渡す
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.is_live = true;
    }
    match session.step_position_notifier() {
        Some(PositionNotifierAction::RetryFailedStream { position, .. }) => {
            assert_eq!(position, 0.0);
        }
        _ => panic!("expected RetryFailedStream with position=0.0 for live"),
    }

    // stream_retry_used == true のときは FailActiveStream へ進む
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.stream_retry_used = true;
    }
    match session.step_position_notifier() {
        Some(PositionNotifierAction::FailActiveStream { failure, .. }) => {
            assert_eq!(failure.source, "audio");
            assert_eq!(failure.stage, StreamErrorStage::Demux);
        }
        _ => panic!("expected FailActiveStream when stream_retry_used is true"),
    }
}

#[test]
fn i474_p3_02_decode_stage_error_fails_immediately_without_retry_and_emits_redacted_colon_log() {
    let dir = std::env::temp_dir().join(format!("ytb-i474-p3-02-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let clip = dir.join("clip.mkv");
    generate_av_video(&clip);

    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::default()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        YtdlOptions {
            enabled: true,
            ..YtdlOptions::default()
        },
    );
    let mut events = session.subscribe();
    let _ = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::String("request_log_messages".to_string()),
                Value::String("error".to_string()),
            ],
            request_id: Some(1),
        },
    );

    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(
        crate::model::AudioSpec::null_default(),
        1.0,
    ));
    let track = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: Vec::new(),
        duration: 60.0,
        title: "decode-test".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        12.3,
        Arc::clone(&buffer),
    );
    let video = Arc::new(
        crate::ffmpeg::VideoPlaybackHandle::start(&clip, 0.0).expect("start local video handle"),
    );
    let video_shared = video.shared();
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=decode474".to_string());
        core.playback = Some(playback);
        core.video = Some(video);
        core.duration = Some(60.0);
        core.stream_retry_used = false;
    }

    // 1. audio+video 両方 Decode の場合は再解決せず即 FailActiveStream（source: audio+video）
    let fake_sig = ["SIG", "DECODE", "777"].concat();
    buffer.set_decode_error(format!(
        "pcm failed https://rr1.googlevideo.com/videoplayback?sig={fake_sig}"
    ));
    video_shared.set_decode_error_for_test(
        "[backend: d3d11va-zero-copy, hwdec: d3d11va, output_started: true] surface lost"
            .to_string(),
    );
    match session.step_position_notifier() {
        Some(PositionNotifierAction::FailActiveStream {
            generation,
            failure,
        }) => {
            assert_eq!(failure.source, "audio+video");
            assert_eq!(failure.stage, StreamErrorStage::Decode);
            assert!(failure.message.starts_with("audio: "));
            assert!(failure
                .message
                .contains("; video: [backend: d3d11va-zero-copy"));
            session.fail_active_stream(generation, failure);
        }
        _ => panic!("expected FailActiveStream for Decode stage"),
    }

    let mut collected = Vec::new();
    while let Ok(ev) = events.try_recv() {
        collected.push(ev);
    }
    let log_pos = collected
        .iter()
        .position(|ev| {
            matches!(
                ev,
                SessionEvent::Targeted { client_id: 1, value }
                    if value.get("event").and_then(Value::as_str) == Some("log-message")
                        && value.get("prefix").and_then(Value::as_str) == Some("ytb_player")
            )
        })
        .expect("ytb_player log-message must be emitted");
    let end_pos = collected
        .iter()
        .position(|ev| {
            matches!(
                ev,
                SessionEvent::Broadcast(value)
                    if value.get("event").and_then(Value::as_str) == Some("end-file")
                        && value.get("reason").and_then(Value::as_str) == Some("error")
            )
        })
        .expect("end-file(error) must be emitted");
    assert!(
        log_pos < end_pos,
        "ytb_player log-message must precede end-file(error)"
    );
    let SessionEvent::Targeted { value, .. } = &collected[log_pos] else {
        unreachable!()
    };
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(text.contains("source: audio+video"));
    assert!(text.contains("stage: decode"));
    assert!(text.contains("pos: 12.3s"));
    assert!(text.contains("[backend: d3d11va-zero-copy, hwdec: d3d11va, output_started: true]"));
    assert!(!text.contains(&fake_sig));
    assert!(!text.contains("source=") && !text.contains("stage=") && !text.contains("backend="));

    // 2. audio=Demux + video=Decode の同時失敗は Demux 扱いとなり再解決対象になる
    let buffer2 = Arc::new(crate::model::StreamingPcmBuffer::new(
        crate::model::AudioSpec::null_default(),
        1.0,
    ));
    let track2 = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: Vec::new(),
        duration: 60.0,
        title: "mixed".to_string(),
    };
    let playback2 = PlaybackShared::new_streaming(
        track2,
        PlaybackControl::new(false, 100.0),
        5.0,
        Arc::clone(&buffer2),
    );
    let video2 = Arc::new(
        crate::ffmpeg::VideoPlaybackHandle::start(&clip, 0.0).expect("start second video handle"),
    );
    let video2_shared = video2.shared();
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=mixed474".to_string());
        core.playback = Some(playback2);
        core.video = Some(video2);
        core.stream_retry_used = false;
    }
    buffer2.set_error("demux eof error".to_string());
    video2_shared.set_decode_error_for_test("secondary decode error".to_string());
    match session.step_position_notifier() {
        Some(PositionNotifierAction::RetryFailedStream { failure, .. }) => {
            assert_eq!(failure.source, "audio+video");
            assert_eq!(failure.stage, StreamErrorStage::Demux);
        }
        _ => panic!("expected RetryFailedStream when one side is Demux"),
    }

    session.stop_current_playback(true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn i474_p3_03_retry_failed_stream_does_not_deadlock_on_retry_used_or_missing_source_or_stale_gen() {
    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::default()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        YtdlOptions {
            enabled: true,
            ..YtdlOptions::default()
        },
    );
    let mut events = session.subscribe();
    let _ = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::String("request_log_messages".to_string()),
                Value::String("error".to_string()),
            ],
            request_id: Some(1),
        },
    );

    let failure = ActiveStreamFailure {
        source: "video",
        stage: StreamErrorStage::Demux,
        position: 20.0,
        message: "read error".to_string(),
    };

    // 1. 世代不一致なら何もせず即 return
    let gen0 = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation = 5;
        core.source_url = Some("https://www.youtube.com/watch?v=stale".to_string());
        core.stream_retry_used = false;
        core.generation
    };
    session.retry_failed_stream(
        "https://www.youtube.com/watch?v=stale".to_string(),
        20.0,
        gen0 - 1,
        false,
        failure.clone(),
    );
    assert!(events.try_recv().is_err());

    // 2. stream_retry_used == true で呼んでもデッドロックせず fail_active_stream_locked へ落ちる
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.stream_retry_used = true;
    }
    session.retry_failed_stream(
        "https://www.youtube.com/watch?v=stale".to_string(),
        20.0,
        gen0,
        false,
        failure.clone(),
    );
    let mut saw_log = false;
    let mut saw_end = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            SessionEvent::Targeted { value, .. }
                if value.get("prefix").and_then(Value::as_str) == Some("ytb_player") =>
            {
                saw_log = true;
            }
            SessionEvent::Broadcast(value)
                if value.get("event").and_then(Value::as_str) == Some("end-file")
                    && value.get("reason").and_then(Value::as_str) == Some("error") =>
            {
                saw_end = true;
            }
            _ => {}
        }
    }
    assert!(saw_log && saw_end);

    // 3. source_url 消失時もデッドロックせず fail_active_stream_locked へ落ちる
    let gen1 = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = None;
        core.stream_retry_used = false;
        core.generation
    };
    session.retry_failed_stream(
        "https://www.youtube.com/watch?v=gone".to_string(),
        20.0,
        gen1,
        false,
        failure,
    );
    let mut saw_log2 = false;
    let mut saw_end2 = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            SessionEvent::Targeted { value, .. }
                if value.get("prefix").and_then(Value::as_str) == Some("ytb_player") =>
            {
                saw_log2 = true;
            }
            SessionEvent::Broadcast(value)
                if value.get("event").and_then(Value::as_str) == Some("end-file")
                    && value.get("reason").and_then(Value::as_str) == Some("error") =>
            {
                saw_end2 = true;
            }
            _ => {}
        }
    }
    assert!(saw_log2 && saw_end2);
}

#[test]
fn i474_p3_04_fail_load_emits_two_runtime_log_lines_for_retry_and_explicit_stop_clears_origin() {
    let session = session();
    let mut events = session.subscribe();
    let _ = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::String("request_log_messages".to_string()),
                Value::String("error".to_string()),
            ],
            request_id: Some(1),
        },
    );

    let fake_sig = ["SIG", "RETRY", "555"].concat();
    let gen1 = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation = 10;
        core.retry_origin_failure = Some(ActiveStreamFailure {
            source: "video",
            stage: StreamErrorStage::Demux,
            position: 98.7,
            message: format!(
                "Server returned 403 Forbidden https://rr1.googlevideo.com/videoplayback?sig={fake_sig}"
            ),
        });
        core.generation
    };

    // 再解決失敗時は元原因と再解決失敗原因の 2 行が ytdl_hook / end-file より先に送出される
    let ytdl_diag = vec![YtdlDiagnostic {
        level: "error".to_string(),
        text: "ERROR: yt-dlp resolve failed\n".to_string(),
    }];
    session.fail_load(
        gen1,
        format!("resolve failed https://rr2.googlevideo.com/v?sig={fake_sig}"),
        ytdl_diag,
    );

    let mut ytb_player_lines = Vec::new();
    let mut ytdl_idx = None;
    let mut end_idx = None;
    let mut idx = 0usize;
    while let Ok(ev) = events.try_recv() {
        match &ev {
            SessionEvent::Targeted { value, .. } => {
                let prefix = value.get("prefix").and_then(Value::as_str);
                let text = value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if prefix == Some("ytb_player") {
                    ytb_player_lines.push((idx, text.to_string()));
                } else if prefix == Some("ytdl_hook") {
                    ytdl_idx = Some(idx);
                }
            }
            SessionEvent::Broadcast(value)
                if value.get("event").and_then(Value::as_str) == Some("end-file")
                    && value.get("reason").and_then(Value::as_str) == Some("error") =>
            {
                end_idx = Some(idx);
            }
            _ => {}
        }
        idx += 1;
    }
    assert_eq!(
        ytb_player_lines.len(),
        2,
        "元原因と再解決失敗原因の 2 行が送出されること"
    );
    assert!(ytb_player_lines[0]
        .1
        .contains("ERROR: playback failed (source: video, stage: demux, pos: 98.7s):"));
    assert!(ytb_player_lines[1]
        .1
        .contains("ERROR: stream retry failed (source: video, stage: load):"));
    for (_, line) in &ytb_player_lines {
        assert!(!line.contains(&fake_sig));
    }
    let last_runtime_idx = ytb_player_lines[1].0;
    assert!(last_runtime_idx < ytdl_idx.expect("ytdl_hook event"));
    assert!(ytdl_idx.unwrap() < end_idx.expect("end-file event"));

    // 明示 stop で retry_origin_failure がクリアされ、次ロード失敗へ残留・誤添付されないこと
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.retry_origin_failure = Some(ActiveStreamFailure {
            source: "audio",
            stage: StreamErrorStage::Demux,
            position: 10.0,
            message: "stale origin".to_string(),
        });
    }
    let (_, gen2) = session.stop_current_playback(true);
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .retry_origin_failure
        .is_none());
    session.fail_load(gen2, "fresh load error".to_string(), Vec::new());
    while let Ok(ev) = events.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            assert_ne!(
                value.get("prefix").and_then(Value::as_str),
                Some("ytb_player"),
                "通常初回ロード失敗へ前動画の retry_origin_failure が混入してはならない"
            );
        }
    }

    // finish_media_load 成功時も retry_origin_failure がクリアされること
    let gen3 = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.retry_origin_failure = Some(ActiveStreamFailure {
            source: "audio",
            stage: StreamErrorStage::Demux,
            position: 5.0,
            message: "origin before reload success".to_string(),
        });
        core.generation
    };
    let track = AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: vec![0.0; 96],
        duration: 0.001,
        title: "ok".to_string(),
    };
    session.finish_media_load(
        gen3,
        LoadedMedia {
            duration: track.duration,
            is_live: false,
            live_pts_anchor: None,
            demux_reconnect: None,
            title: track.title.clone(),
            audio_track: Some(track),
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
            resolved_manifest: None,
        },
        0.0,
        false,
        Vec::new(),
    );
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .retry_origin_failure
        .is_none());
    session.stop_current_playback(true);
}

#[test]
fn i482_ses_01_stream_retry_recovery_anchor_and_max_three_cap() {
    let session = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::default()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        YtdlOptions {
            enabled: true,
            ..YtdlOptions::default()
        },
    );
    let make_streaming_playback = |pos: f64| {
        let track = AudioTrack {
            spec: crate::model::AudioSpec::null_default(),
            samples: Vec::new(),
            duration: 600.0,
            title: "long-vod".to_string(),
        };
        let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(
            crate::model::AudioSpec::null_default(),
            2.0,
        ));
        // paused_for_cache(&core) が false（正常再生状態）となるよう PCM を投入する
        buffer
            .push_samples(&[0.0; 2048], || false)
            .expect("push samples");
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            pos,
            Arc::clone(&buffer),
        );
        (playback, buffer)
    };
    let make_progress_near_ready = |elapsed_secs: u64, advance_secs: f64, last_pos: f64| {
        let mut progress = StreamRetryRecoveryProgress::default();
        let start = Instant::now() - Duration::from_secs(120);
        let steps = elapsed_secs.max(1);
        let pos_step = advance_secs / steps as f64;
        progress.note_active_tick(start, last_pos - advance_secs, 1.0, false);
        for i in 1..=steps {
            let t = start + Duration::from_secs(i);
            let p = last_pos - advance_secs + pos_step * i as f64;
            let _ = progress.note_active_tick(t, p, 1.0, false);
        }
        progress
    };

    // 1. retry_origin_failure を持つ再解決ロード完了時に stream_retry_recovery が設定されること
    let gen1 = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=i482test".to_string());
        core.stream_retry_used = true;
        core.stream_retry_count = 1;
        core.retry_origin_failure = Some(ActiveStreamFailure {
            source: "audio",
            stage: StreamErrorStage::Demux,
            position: 100.0,
            message: "origin".to_string(),
        });
        core.generation
    };
    session.finish_media_load(
        gen1,
        LoadedMedia {
            duration: 600.0,
            is_live: false,
            live_pts_anchor: None,
            demux_reconnect: None,
            title: "long-vod".to_string(),
            audio_track: None,
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
            resolved_manifest: None,
        },
        100.0,
        false,
        Vec::new(),
    );
    {
        let core = session.core.lock().expect("session core poisoned");
        assert!(core.retry_origin_failure.is_none());
        assert!(
            core.stream_retry_recovery.is_some(),
            "再解決成功時に stream_retry_recovery が設定されること"
        );
    }

    // 2. 既にエラーが発生している tick では 60 秒経過済みでも回復せず FailActiveStream で即打ち切り
    let (playback_err, buffer_err) = make_streaming_playback(110.0);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback_err);
        core.pause = false;
        core.eof_reached = false;
        core.stream_retry_recovery = Some(make_progress_near_ready(59, 6.0, 109.5));
    }
    buffer_err.set_error("premature eof".to_string());
    assert!(matches!(
        session.step_position_notifier(),
        Some(PositionNotifierAction::FailActiveStream { .. })
    ));
    assert!(
        session
            .core
            .lock()
            .expect("session core poisoned")
            .stream_retry_used,
        "エラー発生済み tick で stream_retry_used が回復してはならない"
    );

    // 3. 正常再生 tick で 60 秒以上かつ 5 秒以上連続進行を満たすと stream_retry_used が回復し、
    //    その後のエラーで RetryFailedStream 可能になる
    let (playback_ok, buffer_ok) = make_streaming_playback(110.0);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback_ok);
        core.pause = false;
        core.eof_reached = false;
        core.stream_retry_used = true;
        core.stream_retry_count = 1;
        core.stream_retry_recovery = Some(make_progress_near_ready(59, 6.0, 109.5));
    }
    // まずエラーなしの正常再生 tick を踏んで回復を確定する
    let _ = session.step_position_notifier();
    {
        let core = session.core.lock().expect("session core poisoned");
        assert!(
            !core.stream_retry_used,
            "エラーなし正常再生 tick で 60s + 5s 進行を満たしたら回復すること"
        );
        assert!(core.stream_retry_recovery.is_none());
    }
    buffer_ok.set_error("later demux failure".to_string());
    assert!(matches!(
        session.step_position_notifier(),
        Some(PositionNotifierAction::RetryFailedStream { .. })
    ));

    // 4. pause 中は正常再生 tick とみなされず回復しない（しかも pause 解除直後の 1 tick で壁時計 60 秒を加算しない）
    let (playback_pause, _buffer_pause) = make_streaming_playback(110.0);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback_pause);
        core.pause = true;
        core.stream_retry_used = true;
        core.stream_retry_count = 1;
        core.stream_retry_recovery = Some(StreamRetryRecoveryProgress::default());
    }
    let _ = session.step_position_notifier();
    {
        let mut core = session.core.lock().expect("session core poisoned");
        assert!(core.stream_retry_used);
        core.pause = false;
    }
    let _ = session.step_position_notifier();
    assert!(
        session
            .core
            .lock()
            .expect("session core poisoned")
            .stream_retry_used,
        "pause 解除直後の初回 tick だけでは 60 秒経過せず回復しないこと"
    );

    // 5. ライブ配信は位置進行なしでも正常再生 60 秒経過で回復する
    let (playback_live, buffer_live) = make_streaming_playback(100.0);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback_live);
        core.is_live = true;
        core.pause = false;
        core.stream_retry_used = true;
        core.stream_retry_count = 2;
        core.stream_retry_recovery = Some(make_progress_near_ready(59, 0.0, 100.0));
    }
    let _ = session.step_position_notifier();
    assert!(
        !session
            .core
            .lock()
            .expect("session core poisoned")
            .stream_retry_used
    );
    buffer_live.set_error("live reset".to_string());
    assert!(matches!(
        session.step_position_notifier(),
        Some(PositionNotifierAction::RetryFailedStream { position, .. }) if position == 0.0
    ));

    // 6. 上限 3 回到達後 (stream_retry_count == 3) は正常再生 60 秒 + 進行後でも回復せず FailActiveStream
    let (playback_cap, buffer_cap) = make_streaming_playback(200.0);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = Some(playback_cap);
        core.is_live = false;
        core.stream_retry_used = true;
        core.stream_retry_count = MAX_STREAM_RETRIES_PER_MEDIA;
        core.stream_retry_recovery = Some(make_progress_near_ready(59, 10.0, 199.5));
    }
    let _ = session.step_position_notifier();
    assert!(
        session
            .core
            .lock()
            .expect("session core poisoned")
            .stream_retry_used
    );
    buffer_cap.set_error("4th failure".to_string());
    assert!(matches!(
        session.step_position_notifier(),
        Some(PositionNotifierAction::FailActiveStream { .. })
    ));
    let gen_cap = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.stream_retry_used = false;
        core.generation
    };
    assert!(matches!(
        session.step_position_notifier(),
        Some(PositionNotifierAction::FailActiveStream { .. })
    ));
    let mut events = session.subscribe();
    session.retry_failed_stream(
        "https://www.youtube.com/watch?v=i482test".to_string(),
        200.0,
        gen_cap,
        false,
        ActiveStreamFailure {
            source: "audio",
            stage: StreamErrorStage::Demux,
            position: 200.0,
            message: "4th failure".to_string(),
        },
    );
    let mut saw_end_error = false;
    while let Ok(ev) = events.try_recv() {
        if let SessionEvent::Broadcast(value) = ev {
            if value.get("event").and_then(Value::as_str) == Some("end-file")
                && value.get("reason").and_then(Value::as_str) == Some("error")
            {
                saw_end_error = true;
            }
        }
    }
    assert!(
        saw_end_error,
        "stream_retry_count 上限到達時は retry_failed_stream でも end-file(error) へ落ちること"
    );

    // 7. ライブ復帰フォールバック等（retry_origin_failure == None だが stream_retry_used == true）の
    //    finish_media_load でも上限未満なら回復トラッカが再設定されること
    let gen_fallback = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.stream_retry_used = true;
        core.stream_retry_count = 1;
        core.retry_origin_failure = None;
        core.stream_retry_recovery = None;
        core.generation
    };
    session.finish_media_load(
        gen_fallback,
        LoadedMedia {
            duration: 0.0,
            is_live: true,
            live_pts_anchor: None,
            demux_reconnect: None,
            title: "live-fallback".to_string(),
            audio_track: None,
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
            resolved_manifest: None,
        },
        0.0,
        false,
        Vec::new(),
    );
    {
        let core = session.core.lock().expect("session core poisoned");
        assert!(
            core.stream_retry_recovery.is_some(),
            "stream_retry_used==true かつ上限未満の再ロードでは回復トラッカが張り直されること"
        );
    }

    // 8. 新規 URL への切替で stream_retry_count / stream_retry_used / recovery がリセットされる
    let _ = session.stop_current_playback_for_load("https://www.youtube.com/watch?v=next_video");
    {
        let core = session.core.lock().expect("session core poisoned");
        assert!(!core.stream_retry_used);
        assert_eq!(core.stream_retry_count, 0);
        assert!(core.stream_retry_recovery.is_none());
    }
}

#[test]
fn i482_ses_02_recovery_progress_excludes_pause_and_forward_seek_and_recovers_after_backward_seek()
{
    let t0 = Instant::now();

    // (a) 一時停止中の 120 秒壁時計経過と、前方シーク (+30s ジャンプ) は安定再生に算入されないこと
    let mut progress = StreamRetryRecoveryProgress::default();
    assert!(!progress.note_active_tick(t0, 100.0, 1.0, false));
    progress.pause_tracking();
    // 120 秒後に再開して前方シーク済み位置 130.0s で 1 tick -> elapsed=0, advance=0 のまま
    assert!(!progress.note_active_tick(t0 + Duration::from_secs(120), 130.0, 1.0, false));
    // 1 秒後に前方シークで +30s ジャンプしても連続進行には算入されない
    assert!(!progress.note_active_tick(t0 + Duration::from_secs(121), 160.0, 1.0, false));
    // 1 tick の壁時計が 120 秒飛んでも上限 2 秒でクランプされ 60 秒に達しない
    assert!(!progress.note_active_tick(t0 + Duration::from_secs(241), 161.0, 1.0, false));

    // (b) 終端付近 597.0s から先頭 0.0s へ後方シークした後でも、実再生 60 秒 + 連続 5 秒進行で回復すること
    let mut back = StreamRetryRecoveryProgress::default();
    assert!(!back.note_active_tick(t0, 597.0, 1.0, false));
    back.pause_tracking();
    let mut now = t0 + Duration::from_secs(1);
    let mut pos = 0.0;
    assert!(!back.note_active_tick(now, pos, 1.0, false));
    let mut recovered = false;
    for _ in 0..60 {
        now += Duration::from_secs(1);
        pos += 0.1; // 60 秒で合計 6.0 秒進行
        if back.note_active_tick(now, pos, 1.0, false) {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "後方シーク後でも実再生 60 秒 + 連続 5 秒以上進行すれば回復すること"
    );
}

#[test]
fn w2b_2_time_pos_throttle_keeps_non_time_pos_immediate_and_resets_on_control_ops() {
    use serde_json::json;

    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let mut events = session.subscribe();
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        10.0,
    );
    let generation = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation += 1;
        core.generation
    };
    session.finish_load(generation, track, 0.0);

    // time-pos / paused-for-cache / frame-drop-count を監視登録
    for (id, prop) in [(1_u64, "time-pos"), (2, "paused-for-cache")] {
        let _ = session.handle_command(
            1,
            CommandRequest {
                command: vec![json!("observe_property"), json!(id), json!(prop)],
                request_id: Some(id),
            },
        );
    }
    while events.try_recv().is_ok() {}

    // 1 回目の位置進行はスロットル未設定なので即通知されること
    {
        let core = session.core.lock().expect("session core poisoned");
        core.playback.as_ref().unwrap().clock.advance(4_800); // +0.1s
    }
    assert!(session.step_position_notifier().is_none());
    let mut saw_time_pos = 0usize;
    while let Ok(ev) = events.try_recv() {
        let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
        if value.get("name").and_then(Value::as_str) == Some("time-pos") {
            saw_time_pos += 1;
        }
    }
    assert_eq!(saw_time_pos, 1, "初回 time-pos は即座に通知されること");

    // 85ms 未満の連続進行では time-pos がスロットル抑止されること
    {
        let core = session.core.lock().expect("session core poisoned");
        core.playback.as_ref().unwrap().clock.advance(4_800); // +0.1s
    }
    assert!(session.step_position_notifier().is_none());
    let mut throttled_time_pos = 0usize;
    while let Ok(ev) = events.try_recv() {
        let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
        if value.get("name").and_then(Value::as_str) == Some("time-pos") {
            throttled_time_pos += 1;
        }
    }
    assert_eq!(
        throttled_time_pos, 0,
        "85ms 以内の連続 tick で time-pos がスロットルされること"
    );

    // スロットル中でも pause 切替時は最新 time-pos が即時送出され、
    // かつ last_time_pos_emitted_at が None へリセットされること
    let pause_outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![json!("set_property"), json!("pause"), json!(true)],
            request_id: Some(10),
        },
    );
    assert_eq!(pause_outcome.response.error, "success");
    let pause_time_pos = pause_outcome.events.iter().find_map(|ev| {
        let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
        (value.get("name").and_then(Value::as_str) == Some("time-pos"))
            .then(|| value.get("data").and_then(Value::as_f64))
            .flatten()
    });
    assert!(
        pause_time_pos.is_some_and(|pos| (pos - 0.2).abs() < 0.02),
        "pause 遷移時にスロットル中だった最新 time-pos (約 0.2s) が即時送出されること: {:?}",
        pause_outcome.events
    );
    assert!(
        session
            .core
            .lock()
            .expect("session core poisoned")
            .last_time_pos_emitted_at
            .is_none(),
        "pause 切替で time-pos スロットルが None リセットされること"
    );

    // リセット直後は 85ms 待たずに次回の time-pos 変化が即時通知されること
    let resume_outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![json!("set_property"), json!("pause"), json!(false)],
            request_id: Some(11),
        },
    );
    assert_eq!(resume_outcome.response.error, "success");
    while events.try_recv().is_ok() {}
    {
        let core = session.core.lock().expect("session core poisoned");
        core.playback.as_ref().unwrap().clock.advance(4_800);
    }
    assert!(session.step_position_notifier().is_none());
    let mut resumed_time_pos = 0usize;
    while let Ok(ev) = events.try_recv() {
        let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
        if value.get("name").and_then(Value::as_str) == Some("time-pos") {
            resumed_time_pos += 1;
        }
    }
    assert_eq!(
        resumed_time_pos, 1,
        "pause 切替でスロットルリセット後は time-pos が即時通知されること"
    );

    // seek_to_locked および stop_current_playback_matching でも None リセットされること
    let _ = session.seek_to(2.0, Some(12));
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .last_time_pos_emitted_at
        .is_none());
    session.stop_current_playback_matching(true, None, None, false);
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .last_time_pos_emitted_at
        .is_none());
}

#[test]
fn w2b_2_toggle_pause_from_window_input_flushes_throttled_time_pos() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let mut events = session.subscribe();
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        10.0,
    );
    let generation = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation += 1;
        core.generation
    };
    session.finish_load(generation, track, 0.0);
    let _ = session.observe_property(1, 1, "pause", Some(1));
    let _ = session.observe_property(1, 2, "time-pos", Some(2));
    while events.try_recv().is_ok() {}

    // 1 回目の通知後、85ms スロットル窓内でさらに再生を進める
    {
        let core = session.core.lock().expect("session core poisoned");
        core.playback.as_ref().unwrap().clock.advance(4_800); // 0.1s
    }
    assert!(session.step_position_notifier().is_none());
    while events.try_recv().is_ok() {}
    {
        let core = session.core.lock().expect("session core poisoned");
        core.playback.as_ref().unwrap().clock.advance(9_600); // +0.2s => 0.3s
    }
    assert!(session.step_position_notifier().is_none());
    assert!(events.try_recv().is_err(), "スロットル中は time-pos 未送出");

    // 窓 UI から一時停止すると pause=true と同時に最新 time-pos (0.3s) が送出されること
    session.toggle_pause_from_window_input();
    let mut saw_pause = false;
    let mut flushed_pos = None;
    while let Ok(ev) = events.try_recv() {
        let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
        match value.get("name").and_then(Value::as_str) {
            Some("pause") if value.get("data") == Some(&Value::Bool(true)) => saw_pause = true,
            Some("time-pos") => flushed_pos = value.get("data").and_then(Value::as_f64),
            _ => {}
        }
    }
    assert!(saw_pause, "窓 UI 一時停止で pause=true が送出されること");
    assert!(
        flushed_pos.is_some_and(|pos| (pos - 0.3).abs() < 0.02),
        "窓 UI 一時停止時にスロットル中だった最新 time-pos (約 0.3s) が即時送出されること: {flushed_pos:?}"
    );
}

#[tokio::test]
async fn w2b_2_ui_ontop_and_fullscreen_wake_paused_session_observers() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.pause = true;
    }
    assert!(
        !session.position_notifier_active(),
        "一時停止・未ロード時は 100ms 周期アームが無効であること"
    );
    let _ = session.observe_property(1, 1, "ontop", Some(1));
    let _ = session.observe_property(1, 2, "fullscreen", Some(2));
    let mut events = session.subscribe();
    session.start_position_notifier();
    tokio::task::yield_now().await;

    session.window_link().set_ontop_from_ui(true);
    let ontop_ev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = events.recv().await.expect("session event channel open");
            let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
            if value.get("name").and_then(Value::as_str) == Some("ontop") {
                return value;
            }
        }
    })
    .await
    .expect("一時停止中でも set_ontop_from_ui が state_notify を起床させること");
    assert_eq!(ontop_ev.get("data"), Some(&Value::Bool(true)));

    session.window_link().set_fullscreen_from_ui(true);
    let fs_ev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = events.recv().await.expect("session event channel open");
            let (SessionEvent::Targeted { value, .. } | SessionEvent::Broadcast(value)) = ev;
            if value.get("name").and_then(Value::as_str) == Some("fullscreen") {
                return value;
            }
        }
    })
    .await
    .expect("一時停止中でも set_fullscreen_from_ui が state_notify を起床させること");
    assert_eq!(fs_ev.get("data"), Some(&Value::Bool(true)));

    session.request_shutdown();
}

#[tokio::test]
async fn devlost_08_render_failure_transitions_active_stream_to_fail_without_demux_retry() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let spec = crate::model::AudioSpec::null_default();
    let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 10.0,
        title: "stream".to_string(),
    };
    let playback =
        PlaybackShared::new_streaming(track, PlaybackControl::new(false, 100.0), 0.0, buffer);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation = 7;
        core.playback = Some(playback);
        core.source_url = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string());
    }

    // 描画エラーを報告すると ytdl リトライ可能 URL でも RetryFailedStream にはならず
    // StreamErrorStage::Render で FailActiveStream へ遷移すること。
    session.window_link().report_render_failure(
        "[stage: render, reason: 0x887A0005] D3D11 デバイスロスト復旧の上限回数に到達しました"
            .to_string(),
    );
    let action = session
        .step_position_notifier()
        .expect("render_failure により FailActiveStream が返ること");
    match action {
        super::playback_loop::PositionNotifierAction::FailActiveStream {
            generation,
            failure,
        } => {
            assert_eq!(generation, 7);
            assert_eq!(failure.source, "render");
            assert_eq!(failure.stage, StreamErrorStage::Render);
            assert!(failure.message.contains("stage: render"));
            assert!(!failure.message.contains('='));
        }
        _ => panic!("FailActiveStream を期待したが別アクションだった"),
    }

    // アクティブストリームが無くなった後は render_failure が残っていても再発火しない。
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.playback = None;
        core.video = None;
    }
    assert!(session.step_position_notifier().is_none());
    session.request_shutdown();
}

#[test]
fn smtc_01_set_smtc_meta_ipc_updates_window_link_and_rejects_invalid() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_count_cb = Arc::clone(&wake_count);
    session
        .window_link()
        .set_wake_notify(Some(Arc::new(move || {
            wake_count_cb.fetch_add(1, Ordering::AcqRel);
        })));
    let initial_rev = session.window_link().smtc_revision();

    // 正常な初回更新。
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                serde_json::json!("set-smtc-meta"),
                serde_json::json!({
                    "title": "Sample Song",
                    "artist": "Sample Channel",
                    "can_next": true,
                    "can_previous": false,
                    "enabled": true,
                }),
            ],
            request_id: Some(10),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert_eq!(outcome.response.request_id, Some(10));
    assert_eq!(
        session.window_link().smtc_state(),
        crate::window::WindowSmtcState {
            enabled: true,
            title: Some("Sample Song".to_string()),
            artist: Some("Sample Channel".to_string()),
            can_next: true,
            can_previous: false,
        }
    );
    assert_eq!(session.window_link().smtc_revision(), initial_rev + 1);
    // 再描画を伴う wake 経路は発火させないこと。
    assert_eq!(wake_count.load(Ordering::Acquire), 0);

    // 同一内容の再送では世代が進まないこと。
    let duplicate = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                serde_json::json!("set-smtc-meta"),
                serde_json::json!({
                    "title": "Sample Song",
                    "artist": "Sample Channel",
                    "can_next": true,
                    "can_previous": false,
                    "enabled": true,
                }),
            ],
            request_id: Some(11),
        },
    );
    assert_eq!(duplicate.response.error, "success");
    assert_eq!(session.window_link().smtc_revision(), initial_rev + 1);

    // 部分更新で指定キーのみ上書きされ、未指定キーが維持されること。
    let partial = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                serde_json::json!("set-smtc-meta"),
                serde_json::json!({
                    "can_previous": true,
                    "enabled": false,
                }),
            ],
            request_id: Some(12),
        },
    );
    assert_eq!(partial.response.error, "success");
    assert_eq!(
        session.window_link().smtc_state(),
        crate::window::WindowSmtcState {
            enabled: false,
            title: Some("Sample Song".to_string()),
            artist: Some("Sample Channel".to_string()),
            can_next: true,
            can_previous: true,
        }
    );
    assert_eq!(session.window_link().smtc_revision(), initial_rev + 2);

    // 不正引数は invalid parameter を返し、状態を変更しないこと。
    for (req_id, command) in [
        (13, vec![serde_json::json!("set-smtc-meta")]),
        (
            14,
            vec![serde_json::json!("set-smtc-meta"), serde_json::json!("bad")],
        ),
        (
            15,
            vec![
                serde_json::json!("set-smtc-meta"),
                serde_json::json!({ "can_next": "yes" }),
            ],
        ),
        (
            16,
            vec![
                serde_json::json!("set-smtc-meta"),
                serde_json::json!({ "title": 123 }),
            ],
        ),
    ] {
        let invalid = session.handle_command(
            1,
            CommandRequest {
                command,
                request_id: Some(req_id),
            },
        );
        assert_eq!(invalid.response.error, "invalid parameter");
        assert_eq!(invalid.response.request_id, Some(req_id));
    }
    assert_eq!(session.window_link().smtc_revision(), initial_rev + 2);
}

#[test]
fn smtc_02_media_play_pause_stop_transition_session_pause_without_shutdown() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let mut rx = session.subscribe();
    let observe = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                serde_json::json!("observe_property"),
                serde_json::json!(1),
                serde_json::json!("pause"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(observe.response.error, "success");
    assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));

    // MediaPause で一時停止へ遷移し pause=true が通知されること。
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaPause);
    session.process_window_input_events();
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    let ev = rx.try_recv().expect("pause=true イベントが届くこと");
    match ev {
        SessionEvent::Targeted { value, .. } => {
            assert_eq!(value.get("name"), Some(&serde_json::json!("pause")));
            assert_eq!(value.get("data"), Some(&Value::Bool(true)));
        }
        other => panic!("Targeted pause event expected, got {other:?}"),
    }

    // すでに一時停止中の MediaPause は重複イベントを出さないこと。
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaPause);
    session.process_window_input_events();
    assert!(rx.try_recv().is_err());

    // MediaPlay で再生再開へ遷移し pause=false が通知されること。
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaPlay);
    session.process_window_input_events();
    assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));
    let ev = rx.try_recv().expect("pause=false イベントが届くこと");
    match ev {
        SessionEvent::Targeted { value, .. } => {
            assert_eq!(value.get("name"), Some(&serde_json::json!("pause")));
            assert_eq!(value.get("data"), Some(&Value::Bool(false)));
        }
        other => panic!("Targeted pause event expected, got {other:?}"),
    }

    // すでに再生中の MediaPlay は重複イベントを出さないこと。
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaPlay);
    session.process_window_input_events();
    assert!(rx.try_recv().is_err());

    // MediaStop はウィンドウを閉じずに一時停止のみを行うこと。
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaStop);
    session.process_window_input_events();
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    assert!(!session.window_link().is_shutdown());
    let ev = rx
        .try_recv()
        .expect("MediaStop の pause=true イベントが届くこと");
    match ev {
        SessionEvent::Targeted { value, .. } => {
            assert_eq!(value.get("name"), Some(&serde_json::json!("pause")));
            assert_eq!(value.get("data"), Some(&Value::Bool(true)));
        }
        other => panic!("Targeted pause event expected, got {other:?}"),
    }
}

#[test]
fn smtc_03_media_next_and_previous_emit_smtc_action_broadcast_events() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let mut rx = session.subscribe();

    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaNext);
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaPrevious);
    session.process_window_input_events();

    let first = rx.try_recv().expect("next イベントが届くこと");
    match first {
        SessionEvent::Broadcast(value) => assert_eq!(
            value,
            serde_json::json!({
                "event": "smtc-action",
                "action": "next",
            })
        ),
        other => panic!("Broadcast smtc-action expected, got {other:?}"),
    }

    let second = rx.try_recv().expect("previous イベントが届くこと");
    match second {
        SessionEvent::Broadcast(value) => assert_eq!(
            value,
            serde_json::json!({
                "event": "smtc-action",
                "action": "previous",
            })
        ),
        other => panic!("Broadcast smtc-action expected, got {other:?}"),
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn smtc_04_media_play_during_eof_keeps_paused_and_notifier_inactive() {
    let session = PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        10.0,
    );
    let generation = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation += 1;
        core.generation
    };
    session.finish_load(generation, track, 10.0);
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.eof_reached = true;
        core.pause = true;
    }
    session.window_link().set_session_eof_reached(true);
    session.window_link().set_paused(true);
    assert!(
        !session.position_notifier_active(),
        "EOF 待機中は position_notifier_active が false であること"
    );

    let mut rx = session.subscribe();
    let observe = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                serde_json::json!("observe_property"),
                serde_json::json!(1),
                serde_json::json!("pause"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(observe.response.error, "success");
    while rx.try_recv().is_ok() {}

    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MediaPlay);
    session.process_window_input_events();

    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    assert_eq!(
        session.property_value("eof-reached"),
        Some(Value::Bool(true))
    );
    assert!(
        session.window_link().playback_paused(),
        "WindowPlaybackLink の一時停止状態が維持されること"
    );
    assert!(
        !session.position_notifier_active(),
        "EOF 待機中の MediaPlay 後も position_notifier_active が false のままであること"
    );
    assert!(
        rx.try_recv().is_err(),
        "EOF 待機中の MediaPlay では pause=false イベントを送出しないこと"
    );
}

#[test]
fn fbs_zc_01_playing_single_back_step_keeps_cache_disabled_until_consecutive_paused_step() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("vod_frame_step.mkv");
    // キーフレーム間隔 30（15fps で 2.0s 単一 GOP）にし、キーフレーム間シークで先行フレーム蓄積有無を検証する。
    let output = std::process::Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=32x32:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2.0:sample_rate=48000",
            "-c:v",
            "mpeg4",
            "-g",
            "30",
            "-c:a",
            "aac",
        ])
        .arg(&clip)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let session = session();
    let _anchor = load_live_av_session(&session, &clip);
    let video_shared = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.is_live = false;
        core.duration = Some(2.0);
        core.pause = false;
        let shared = core.video.as_ref().expect("video").shared();
        shared.disable_and_clear_frame_cache();
        shared
    };

    let wait_for_decoded_queue = |shared: &crate::ffmpeg::VideoPlaybackShared| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while shared.queue_len() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "デコーダが目標フレームを queue へ投入すること"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    // GOP 内部（0.6s）へ移動して初回逆コマ送りの先行フレーム領域を確保する。
    let seek_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("seek"),
                Value::from(0.6),
                Value::from("absolute"),
            ],
            request_id: Some(79),
        },
    );
    assert_eq!(seek_res.response.error, "success");
    wait_for_decoded_queue(&video_shared);
    assert!(!video_shared.is_frame_cache_enabled());
    assert_eq!(video_shared.cache_len(), 0);

    // 再生中（!was_paused）の初回単発逆コマ送りではフラグも先行フレーム蓄積も有効化しないこと。
    let first = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-back-step")],
            request_id: Some(80),
        },
    );
    assert_eq!(first.response.error, "success");
    assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
    wait_for_decoded_queue(&video_shared);
    assert!(
        !video_shared.is_frame_cache_enabled(),
        "再生中の初回単発 frame-back-step では frame_cache_enabled を有効化しないこと"
    );
    assert_eq!(
        video_shared.cache_len(),
        0,
        "再生中の初回単発 frame-back-step 完了後も先行フレームがキャッシュへ残らないこと"
    );

    // 一時停止中の連続 2 回目から frame_cache_enabled と先行フレーム蓄積を有効化すること。
    let second = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-back-step")],
            request_id: Some(81),
        },
    );
    assert_eq!(second.response.error, "success");
    wait_for_decoded_queue(&video_shared);
    assert!(
        video_shared.is_frame_cache_enabled(),
        "一時停止中の連続 2 回目の frame-back-step で frame_cache_enabled が有効化されること"
    );
    assert!(
        video_shared.cache_len() > 0,
        "一時停止中の連続 2 回目の frame-back-step では先行フレームがキャッシュへ蓄積されること"
    );

    session.stop_current_playback(true);
}

#[test]
fn fbs_zc_02_back_step_rolls_back_frame_cache_on_seek_error_generation_or_resume() {
    assert!(!playback_loop::should_rollback_frame_cache(
        false, 7, 7, true
    ));
    assert!(playback_loop::should_rollback_frame_cache(true, 7, 7, true));
    assert!(playback_loop::should_rollback_frame_cache(
        false, 7, 8, true
    ));
    assert!(playback_loop::should_rollback_frame_cache(
        false, 7, 7, false
    ));

    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("vod_frame_step_rollback.mkv");
    generate_live_test_av_clip(&clip);

    let session = session();
    let _anchor = load_live_av_session(&session, &clip);
    let (video, video_shared) = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.is_live = false;
        core.duration = Some(10.0);
        core.pause = true;
        let video = core.video.as_ref().expect("video").clone();
        let shared = video.shared();
        shared.set_frame_cache_enabled(true);
        shared.push_test_frame_for_pacing(crate::model::TimedYuv420Frame::new(
            0.5,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        ));
        (video, shared)
    };
    assert!(video_shared.cache_lookup(0.5, 0.2).is_some());

    // 停止済みデコーダでエラー状態を残し、frame-back-step 後のロールバックを検証する。
    video.stop();
    let _ = video_shared.set_error("injected seek error".to_string());
    let outcome = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-back-step")],
            request_id: Some(82),
        },
    );
    assert_eq!(outcome.response.error, "success");
    assert!(
        !video_shared.is_frame_cache_enabled(),
        "seek エラー時は frame_cache_enabled を false へ即ロールバックすること"
    );
    assert!(
        video_shared.cache_lookup(0.5, 0.2).is_none(),
        "ロールバック時は frame_cache も破棄すること"
    );

    session.stop_current_playback(true);
}

#[test]
fn fbs_zc_03_jump_to_live_and_fallback_reload_disable_and_clear_frame_cache() {
    let make_frame = |pts: f64| {
        crate::model::TimedYuv420Frame::new(
            pts,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        )
    };

    // 1) 通常 jump-to-live 経路
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("live_jtl_clear.mkv");
    generate_live_test_av_clip(&clip);
    let session_ok = session();
    let _anchor = load_live_av_session(&session_ok, &clip);
    let shared_ok = {
        let core = session_ok.core.lock().expect("session core poisoned");
        core.video.as_ref().expect("video").shared()
    };
    shared_ok.set_frame_cache_enabled(true);
    shared_ok.push_test_frame_for_pacing(make_frame(1.0));
    assert!(shared_ok.cache_lookup(1.0, 0.2).is_some());
    let jump_ok = session_ok.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(83),
        },
    );
    assert_eq!(jump_ok.response.error, "success");
    assert!(!shared_ok.is_frame_cache_enabled());
    assert!(shared_ok.cache_lookup(1.0, 0.2).is_none());
    session_ok.stop_current_playback(true);

    // 2) FallbackReload 経路
    let server = ToggleableClipHttpServer::start(std::fs::read(&clip).expect("read clip"));
    let ytdl_options = YtdlOptions {
        enabled: true,
        executable: "yt-dlp-nonexistent-for-fbs-zc-03-test".to_string(),
        ..YtdlOptions::default()
    };
    let session_fb = PlayerSession::new_with_ytdl(
        Arc::new(NullAudioSink::new()),
        true,
        100.0,
        1.0,
        "auto".to_string(),
        ytdl_options,
    );
    let _anchor_fb = load_live_av_session_from_input(&session_fb, server.media_input());
    let shared_fb = {
        let mut core = session_fb.core.lock().expect("session core poisoned");
        core.source_url = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string());
        core.video.as_ref().expect("video").shared()
    };
    shared_fb.set_frame_cache_enabled(true);
    shared_fb.push_test_frame_for_pacing(make_frame(1.0));
    assert!(shared_fb.cache_lookup(1.0, 0.2).is_some());
    server.start_returning_403();
    let jump_fb = session_fb.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(84),
        },
    );
    assert_eq!(jump_fb.response.error, "success");
    assert!(!shared_fb.is_frame_cache_enabled());
    assert!(shared_fb.cache_lookup(1.0, 0.2).is_none());
    session_fb.stop_current_playback(true);
}

#[test]
fn demux_recon_badge_03_session_wiring_shares_signal_across_dash_and_window_link() {
    let temp = tempfile::tempdir().expect("tempdir");
    let clip = temp.path().join("dash_reconnect_signal.mkv");
    generate_live_test_av_clip(&clip);
    let bytes = std::fs::read(&clip).expect("read clip");
    let video_server = ToggleableClipHttpServer::start(bytes.clone());
    let audio_server = ToggleableClipHttpServer::start(bytes);

    let session = session();
    let signal = session.make_demux_reconnect_signal(0);
    let manifest = StreamManifest {
        original_url: "https://www.youtube.com/watch?v=test".to_string(),
        title: "dash-live-reconnect".to_string(),
        duration_seconds: 0.0,
        is_live: true,
        raw_is_live: Some(true),
        raw_live_status: Some("is_live".to_string()),
        format_expression: "bestvideo+bestaudio".to_string(),
        selected_format_id: "v+a".to_string(),
        video: Some(crate::model::StreamSource {
            url: video_server.url.clone(),
            format_id: "v".to_string(),
            protocol: "http".to_string(),
            extension: "mkv".to_string(),
            headers: Default::default(),
            codec: "h264".to_string(),
            width: Some(64),
            height: Some(64),
            fps: Some(25.0),
        }),
        audio: Some(crate::model::StreamSource {
            url: audio_server.url.clone(),
            format_id: "a".to_string(),
            protocol: "http".to_string(),
            extension: "mkv".to_string(),
            headers: Default::default(),
            codec: "aac".to_string(),
            width: None,
            height: None,
            fps: None,
        }),
        subtitles: Vec::new(),
        expires_at_unix: None,
        resolution_args: Vec::new(),
    };

    let media = super::media_load::load_stream_manifest_with_options(
        &manifest,
        &|| crate::model::AudioSpec::null_default(),
        0.0,
        &YtdlOptions::default(),
        None,
        crate::model::HwDecodeMode::No,
        256 * 1024,
        256 * 1024,
        &SharedZeroCopyDevice::default,
        false,
        || {},
        Some(Arc::clone(&signal)),
    )
    .expect("DASH manifest load should succeed");

    let returned_signal = media
        .demux_reconnect
        .as_ref()
        .expect("LoadedMedia.demux_reconnect must be populated");
    assert!(Arc::ptr_eq(returned_signal, &signal));
    // 呼び出し元 + LoadedMedia + 映像 demux スレッド + 音声 demux スレッドで同一 Arc を共有する。
    assert_eq!(Arc::strong_count(&signal), 4);

    // finish_media_load で WindowPlaybackLink へ登録され、エッジ通知が即反映されること。
    session.finish_media_load(0, media, 0.0, false, Vec::new());
    assert!(!session.window_link.demux_reconnecting());

    let scope = signal.enter_episode();
    assert!(session.window_link.demux_reconnecting());
    drop(scope);
    assert!(!session.window_link.demux_reconnecting());

    // 停止（clear_playback）後は旧世代シグナルの再進入で点灯しないこと。
    session.stop_current_playback(true);
    let stale_scope = signal.enter_episode();
    assert!(!session.window_link.demux_reconnecting());
    drop(stale_scope);
}

#[test]
fn demux_recon_badge_04_direct_http_loadfile_wires_signal_and_local_keeps_none() {
    let temp = tempfile::tempdir().expect("tempdir");
    let clip = temp.path().join("direct_http_reconnect_signal.mkv");
    generate_live_test_av_clip(&clip);
    let bytes = std::fs::read(&clip).expect("read clip");
    let server = ToggleableClipHttpServer::start(bytes);

    let session = session();
    let ytdl_options = YtdlOptions {
        enabled: false,
        ..YtdlOptions::default()
    };

    // 非 yt-dlp 経路でも HTTP(S) URL は demux と LoadedMedia の両方へ同一シグナルを配線する。
    let http_signal = session.make_demux_reconnect_signal(0);
    let (http_result, http_diags) = super::media_load::load_media_target_with_diagnostics(
        &server.url,
        &|| crate::model::AudioSpec::null_default(),
        0.0,
        &ytdl_options,
        "",
        None,
        crate::model::HwDecodeMode::No,
        256 * 1024,
        256 * 1024,
        &SharedZeroCopyDevice::default,
        &|| {},
        Some(Arc::clone(&http_signal)),
    );
    assert!(http_diags.is_empty());
    let http_media = http_result.expect("direct HTTP load should succeed");
    let returned_signal = http_media
        .demux_reconnect
        .as_ref()
        .expect("direct HTTP LoadedMedia.demux_reconnect must be populated");
    assert!(Arc::ptr_eq(returned_signal, &http_signal));
    // 呼び出し元 + LoadedMedia + 単一 demux スレッドで同一 Arc を共有する。
    assert_eq!(Arc::strong_count(&http_signal), 3);
    drop(http_media);
    // LoadedMedia 破棄時に SharedPacketDemuxer::drop がスレッドを join し、参照を解放する。
    assert_eq!(Arc::strong_count(&http_signal), 1);

    // ローカルファイルは Some(signal) を渡しても None を維持し、参照を保持しない。
    let local_signal = session.make_demux_reconnect_signal(1);
    let local_path = clip.to_string_lossy();
    let (local_result, local_diags) = super::media_load::load_media_target_with_diagnostics(
        &local_path,
        &|| crate::model::AudioSpec::null_default(),
        0.0,
        &ytdl_options,
        "",
        None,
        crate::model::HwDecodeMode::No,
        256 * 1024,
        256 * 1024,
        &SharedZeroCopyDevice::default,
        &|| {},
        Some(Arc::clone(&local_signal)),
    );
    assert!(local_diags.is_empty());
    let local_media = local_result.expect("local file load should succeed");
    assert!(local_media.demux_reconnect.is_none());
    assert_eq!(Arc::strong_count(&local_signal), 1);
    drop(local_media);
    assert_eq!(Arc::strong_count(&local_signal), 1);
}

#[test]
fn pr01_volume_and_speed_changed_during_start_on_device_survive_file_loaded() {
    struct HandshakeNullSink {
        inner: NullAudioSink,
        entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl AudioSink for HandshakeNullSink {
        fn spec(&self) -> crate::model::AudioSpec {
            self.inner.spec()
        }

        fn start(
            &self,
            playback: Arc<PlaybackShared>,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            self.inner.start(playback, on_eof)
        }

        fn supports_output_device(&self, _device_name: &str) -> bool {
            true
        }

        fn start_on_device(
            &self,
            playback: Arc<PlaybackShared>,
            device_name: &str,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            if let Some(tx) = self.entered_tx.lock().expect("entered_tx poisoned").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().expect("release_rx poisoned").take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("release signal should arrive");
            }
            self.inner.start_on_device(playback, device_name, on_eof)
        }
    }

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let sink = Arc::new(HandshakeNullSink {
        inner: NullAudioSink::new(),
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
    });
    let session = Arc::new(PlayerSession::new(
        sink,
        true,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        2.0,
    );
    let media = LoadedMedia {
        audio_track: Some(track),
        streaming_audio: None,
        video: None,
        duration: 2.0,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "pr01".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };

    let loader_session = Arc::clone(&session);
    let loader = std::thread::spawn(move || {
        loader_session.finish_media_load(0, media, 0.0, false, Vec::new());
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("start_on_device should be entered");
    let vol_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("volume"),
                serde_json::json!(35.0),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(vol_res.response.error, "success");
    let speed_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("speed"),
                serde_json::json!(1.75),
            ],
            request_id: Some(2),
        },
    );
    assert_eq!(speed_res.response.error, "success");

    release_tx.send(()).expect("release signal should be sent");
    loader.join().expect("loader thread should finish");

    let playback = session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .clone()
        .expect("playback should be attached");
    assert_eq!(playback.control().volume, 35.0);
    assert_eq!(playback.control().speed, 1.75);
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(35.0))
    );
    assert_eq!(
        session.property_value("speed"),
        Some(serde_json::json!(1.75))
    );
    session.stop_current_playback(true);
}

fn run_pr02_split_dash_partial_commit_case(video_commits_ok: bool) {
    let temp = tempfile::tempdir().expect("tempdir");
    let video_clip = temp.path().join("pr02_split_video.mkv");
    let audio_clip = temp.path().join("pr02_split_audio.mkv");
    generate_live_test_av_clip(&video_clip);
    generate_live_test_av_clip(&audio_clip);
    let video_server = ToggleableClipHttpServer::start(std::fs::read(&video_clip).expect("read v"));
    let audio_server = ToggleableClipHttpServer::start(std::fs::read(&audio_clip).expect("read a"));

    let session = session();
    let anchor = Arc::new(crate::demux::LivePtsAnchor::new(0.0));
    let v_opened = crate::demux::SharedPacketDemuxer::open_with_selection_and_live(
        video_server.media_input(),
        None,
        256 * 1024,
        true,
        false,
        crate::demux::DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(Arc::clone(&anchor)),
            reconnect_signal: None,
        },
    )
    .expect("split video open");
    let a_opened = crate::demux::SharedPacketDemuxer::open_with_selection_and_live(
        audio_server.media_input(),
        None,
        256 * 1024,
        false,
        true,
        crate::demux::DemuxLiveConfig {
            is_live: true,
            live_pts_anchor: Some(Arc::clone(&anchor)),
            reconnect_signal: None,
        },
    )
    .expect("split audio open");
    let v_gen_arc = v_opened.demuxer.generation();
    let a_gen_arc = a_opened.demuxer.generation();

    let video = Arc::new(
        crate::ffmpeg::VideoPlaybackHandle::start_shared(
            v_opened.demuxer,
            v_opened.video.expect("v stream"),
            0.0,
            crate::model::HwDecodeMode::No,
            256 * 1024,
            256 * 1024,
            None,
        )
        .expect("v handle"),
    );
    let streaming_audio = Arc::new(
        crate::decode::StreamingAudioDecodeHandle::start_shared(
            a_opened.demuxer,
            a_opened.audio.expect("a stream"),
            crate::model::AudioSpec::null_default(),
            0.0,
            0.0,
            None,
        )
        .expect("a handle"),
    );
    let media = LoadedMedia {
        audio_track: None,
        streaming_audio: Some(streaming_audio),
        video: Some(Arc::clone(&video)),
        duration: 0.0,
        is_live: true,
        live_pts_anchor: Some(Arc::clone(&anchor)),
        demux_reconnect: None,
        title: "pr02-split-dash".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };
    session.finish_media_load(0, media, 0.0, false, Vec::new());

    let log_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("request_log_messages"), Value::from("error")],
            request_id: Some(89),
        },
    );
    assert_eq!(log_res.response.error, "success");

    let mut rx = session.subscribe();
    let res =
        session.jump_to_live_with_split_commit_override(Some(90), |v_prepared, a_prepared| {
            if video_commits_ok {
                let v_res = v_prepared.commit();
                a_prepared.rollback();
                (
                    v_res,
                    Err(YtbError::Ffmpeg("test audio commit failure".into())),
                )
            } else {
                v_prepared.rollback();
                let a_res = a_prepared.commit();
                (
                    Err(YtbError::Ffmpeg("test video commit failure".into())),
                    a_res,
                )
            }
        });

    assert_ne!(res.response.error, "success");
    if video_commits_ok {
        assert_eq!(v_gen_arc.load(Ordering::Acquire), 1);
        assert_eq!(a_gen_arc.load(Ordering::Acquire), 0);
    } else {
        assert_eq!(v_gen_arc.load(Ordering::Acquire), 0);
        assert_eq!(a_gen_arc.load(Ordering::Acquire), 1);
    }
    assert_eq!(
        video.shared().decode_generation(),
        u64::MAX,
        "片側コミット失敗時は映像書き込み世代を復元せず遮断したまま停止すること"
    );
    {
        let core = session.core.lock().expect("session core poisoned");
        assert!(
            core.video.is_none(),
            "片側コミット失敗時は映像が停止されること"
        );
        assert!(
            core.streaming_audio.is_none(),
            "片側コミット失敗時は音声が停止されること"
        );
        assert!(
            !core.seek_in_progress,
            "fail_active_stream_locked 後に seek_in_progress が false であること"
        );
        assert_eq!(core.generation, 1);
    }
    assert!(session.window_link().session_playback_error());
    assert!(!session.window_link().session_reconnecting());

    let mut saw_error_end_file = false;
    let mut saw_demux_log = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            SessionEvent::Broadcast(value)
                if value.get("event").and_then(Value::as_str) == Some("end-file")
                    && value.get("reason").and_then(Value::as_str) == Some("error") =>
            {
                saw_error_end_file = true;
            }
            SessionEvent::Targeted {
                client_id: 1,
                value,
            } if value.get("event").and_then(Value::as_str) == Some("log-message") => {
                let text = value.get("text").and_then(Value::as_str).unwrap_or("");
                if text.contains("source: video+audio") && text.contains("stage: demux") {
                    saw_demux_log = true;
                }
            }
            _ => {}
        }
    }
    assert!(
        saw_error_end_file,
        "片側コミット失敗時に end-file(error) が送出されること"
    );
    assert!(
        saw_demux_log,
        "片側コミット失敗時に source: video+audio, stage: demux のログイベントが送出されること"
    );
}

#[test]
fn pr02_split_dash_live_jump_partial_commit_video_ok_audio_err_fails_stream_without_av_split() {
    run_pr02_split_dash_partial_commit_case(true);
}

#[test]
fn pr02_split_dash_live_jump_partial_commit_video_err_audio_ok_fails_stream_without_av_split() {
    run_pr02_split_dash_partial_commit_case(false);
}

#[test]
fn pr03_eof_unload_skips_stop_after_seek_or_live_jump_advances_seek_seq() {
    // 1. VOD シークで seek_seq が進んだ後の遅延 EOF アンロードは停止をスキップすること
    let vod = Arc::new(PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        false,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        5.0,
    );
    vod.finish_load(0, track, 5.0);
    let (vod_gen, vod_eof_seek_seq) = {
        let mut core = vod.core.lock().expect("session core poisoned");
        core.eof_reached = true;
        (core.generation, core.seek_seq)
    };
    let mut vod_rx = vod.subscribe();
    let seek_res = vod.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("seek"),
                Value::from(1.0),
                Value::from("absolute"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(seek_res.response.error, "success");
    let seek_seq_after_seek = {
        let core = vod.core.lock().expect("session core poisoned");
        assert_ne!(core.seek_seq, vod_eof_seek_seq);
        core.seek_seq
    };
    assert!(
        vod.stop_current_playback_matching_with_events(
            true,
            Some(vod_gen),
            Some(vod_eof_seek_seq),
            true,
            None,
            false,
            |_| vec![SessionEvent::Broadcast(crate::protocol::end_file_event(
                "eof",
            ))],
        )
        .is_none(),
        "seek_seq 進行後の古い EOF アンロードは停止しないこと"
    );
    assert!(vod
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .is_some());
    assert!(vod_rx.try_recv().is_err());

    // seek_seq と eof_reached が一致していれば通常どおり停止し end-file(eof) を送出する
    vod.core.lock().expect("session core poisoned").eof_reached = true;
    assert_eq!(
        vod.stop_current_playback_matching_with_events(
            true,
            Some(vod_gen),
            Some(seek_seq_after_seek),
            true,
            None,
            false,
            |_| vec![SessionEvent::Broadcast(crate::protocol::end_file_event(
                "eof",
            ))],
        ),
        Some((true, vod_gen + 1))
    );
    let event = vod_rx.try_recv().expect("end-file event expected");
    assert!(matches!(
        event,
        SessionEvent::Broadcast(value)
            if value.get("event").and_then(Value::as_str) == Some("end-file")
                && value.get("reason").and_then(Value::as_str) == Some("eof")
    ));

    // 2. ライブ復帰（jump-to-live）で seek_seq が進んだ後の遅延 EOF アンロードもスキップすること
    let temp = tempfile::tempdir().expect("tempdir");
    let clip = temp.path().join("pr03_live_eof.mkv");
    generate_live_test_av_clip(&clip);
    let live = Arc::new(PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        false,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let _anchor = load_live_av_session(&live, &clip);
    let (live_gen, live_eof_seek_seq) = {
        let mut core = live.core.lock().expect("session core poisoned");
        core.eof_reached = true;
        (core.generation, core.seek_seq)
    };
    let mut live_rx = live.subscribe();
    let jump_res = live.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("jump-to-live")],
            request_id: Some(2),
        },
    );
    assert_eq!(jump_res.response.error, "success");
    assert_ne!(
        live.core.lock().expect("session core poisoned").seek_seq,
        live_eof_seek_seq
    );
    assert!(
        live.stop_current_playback_matching_with_events(
            true,
            Some(live_gen),
            Some(live_eof_seek_seq),
            true,
            None,
            false,
            |_| vec![SessionEvent::Broadcast(crate::protocol::end_file_event(
                "eof",
            ))],
        )
        .is_none(),
        "jump-to-live で seek_seq が進んだ後の古い EOF アンロードは停止しないこと"
    );
    assert!(live
        .core
        .lock()
        .expect("session core poisoned")
        .video
        .is_some());
    assert!(live_rx.try_recv().is_err());
    live.stop_current_playback(true);
}

#[test]
fn pr03_eof_unload_skips_stop_when_eof_reached_cleared() {
    let session = Arc::new(PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        false,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        5.0,
    );
    session.finish_load(0, track, 5.0);
    let (generation, seek_seq) = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.eof_reached = true;
        (core.generation, core.seek_seq)
    };
    let mut rx = session.subscribe();

    // seek_seq が同一でも eof_reached が false に戻っていれば誤停止しない
    session
        .core
        .lock()
        .expect("session core poisoned")
        .eof_reached = false;
    assert!(
        session
            .stop_current_playback_matching_with_events(
                true,
                Some(generation),
                Some(seek_seq),
                true,
                None,
                false,
                |_| vec![SessionEvent::Broadcast(crate::protocol::end_file_event(
                    "eof",
                ))],
            )
            .is_none(),
        "eof_reached が解除済みなら EOF アンロードをスキップすること"
    );
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .is_some());
    assert!(rx.try_recv().is_err());

    // eof_reached が true かつ seek_seq が一致すれば停止して end-file(eof) を送出する
    session
        .core
        .lock()
        .expect("session core poisoned")
        .eof_reached = true;
    assert_eq!(
        session.stop_current_playback_matching_with_events(
            true,
            Some(generation),
            Some(seek_seq),
            true,
            None,
            false,
            |_| vec![SessionEvent::Broadcast(crate::protocol::end_file_event(
                "eof",
            ))],
        ),
        Some((true, generation + 1))
    );
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .is_none());
    let event = rx.try_recv().expect("end-file event expected");
    assert!(matches!(
        event,
        SessionEvent::Broadcast(value)
            if value.get("event").and_then(Value::as_str) == Some("end-file")
                && value.get("reason").and_then(Value::as_str) == Some("eof")
    ));
}

#[test]
fn pr03_pr16_eof_unload_does_not_stop_after_forward_frame_step_cache_hit() {
    let make_frame = |pts: f64| {
        crate::model::TimedYuv420Frame::new(
            pts,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        )
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let clip = temp.path().join("pr03_pr16_forward_step.mkv");
    generate_live_test_av_clip(&clip);
    let session = Arc::new(PlayerSession::new(
        Arc::new(NullAudioSink::new()),
        false,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let _anchor = load_live_av_session(&session, &clip);
    let (video, video_shared, generation, eof_seek_seq) = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.is_live = false;
        core.duration = Some(5.0);
        core.pause = true;
        core.fallback_base = 1.0;
        core.fallback_started = Instant::now();
        core.eof_reached = true;
        let video = core.video.clone().expect("video");
        let shared = video.shared();
        (video, shared, core.generation, core.seek_seq)
    };
    video.stop();
    video_shared.clear_queue_keep_cache();
    let target = 1.0 + video_shared.params().frame_interval();
    video_shared.push_test_frame_for_pacing(make_frame(target));
    session.window_link().set_session_eof_reached(true);

    let obs = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                serde_json::json!(1),
                Value::from("eof-reached"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(obs.response.error, "success");

    let mut rx = session.subscribe();
    let step_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-step")],
            request_id: Some(2),
        },
    );
    assert_eq!(step_res.response.error, "success");
    assert_eq!(
        session.core.lock().expect("session core poisoned").seek_seq,
        eof_seek_seq.wrapping_add(1)
    );
    assert!(
        !session
            .core
            .lock()
            .expect("session core poisoned")
            .eof_reached
    );
    assert!(!session.window_link().session_eof_reached());
    assert!(
        step_res.events.iter().any(|event| matches!(
            event,
            SessionEvent::Targeted { client_id: 1, value }
                if value.get("name").and_then(Value::as_str) == Some("eof-reached")
                    && value.get("data") == Some(&Value::Bool(false))
        )),
        "前進コマ送りキャッシュ命中で eof-reached=false が通知されること"
    );

    // 遅延到着した ytb-eof-unload が古い seek_seq と require_eof_reached=true で呼ばれても停止しない
    assert!(
        session
            .stop_current_playback_matching_with_events(
                true,
                Some(generation),
                Some(eof_seek_seq),
                true,
                None,
                false,
                |_| vec![SessionEvent::Broadcast(crate::protocol::end_file_event(
                    "eof",
                ))],
            )
            .is_none(),
        "前進コマ送りキャッシュ命中復帰後の遅延 EOF アンロードは停止しないこと"
    );
    assert!(session
        .core
        .lock()
        .expect("session core poisoned")
        .video
        .is_some());
    assert!(rx.try_recv().is_err());
    session.stop_current_playback(true);
}

/// ライブ配信でも表示キューの次フレームを前進表示しつつ `frame_cache_enabled == false` を維持し、
/// キュー空時はライブシーク禁止（no-op）のまま `seek_seq`・`eof_reached` 整合を保つことを検証する。
#[test]
fn pr16_forward_frame_step_cache_hit_guards_live_increments_seek_seq_and_notifies_eof_false() {
    let make_frame = |pts: f64| {
        crate::model::TimedYuv420Frame::new(
            pts,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        )
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let clip = temp.path().join("pr16_forward_step.mkv");
    generate_live_test_av_clip(&clip);
    let session = session();
    let _anchor = load_live_av_session(&session, &clip);
    let (video, video_shared, initial_seek_seq) = {
        let mut core = session.core.lock().expect("session core poisoned");
        core.pause = true;
        core.fallback_base = 1.0;
        core.fallback_started = Instant::now();
        core.eof_reached = true;
        let video = core.video.clone().expect("video");
        let shared = video.shared();
        (video, shared, core.seek_seq)
    };
    video.stop();
    let interval = video_shared.params().frame_interval();
    video_shared.clear_queue_keep_cache();
    let target1 = 1.0 + interval;
    video_shared.push_test_frame_for_pacing(make_frame(target1));
    session.window_link().set_session_eof_reached(true);
    assert!(
        !video_shared.is_frame_cache_enabled(),
        "ライブ配信の初期状態で frame_cache_enabled が false であること"
    );
    assert!(video_shared.presented_pts_seconds().is_none());

    let obs = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                serde_json::json!(1),
                Value::from("eof-reached"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(obs.response.error, "success");

    // 1. ライブ配信中でも表示キューの次フレームを実際に前進表示し、
    //    frame_cache_enabled == false を維持したまま seek_seq 加算・eof_reached=false 通知を行う
    let live_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-step")],
            request_id: Some(2),
        },
    );
    assert_eq!(live_res.response.error, "success");
    assert_eq!(video_shared.queue_len(), 0);
    assert!(video_shared.has_step_frame());
    let live_presented = video_shared
        .presented_pts_seconds()
        .expect("ライブ前進コマ送りで次フレームが提示されること");
    assert!(
        (live_presented - target1).abs() < 1e-6,
        "ライブ前進コマ送り後の提示 PTS が次フレームに一致すること: {live_presented} vs {target1}"
    );
    assert!(
        !video_shared.is_frame_cache_enabled(),
        "ライブ前進コマ送りでも frame_cache_enabled が false のまま維持されること"
    );
    {
        let core = session.core.lock().expect("session core poisoned");
        assert_eq!(core.seek_seq, initial_seek_seq.wrapping_add(1));
        assert!(!core.eof_reached);
    }
    assert!(!session.window_link().session_eof_reached());
    assert!(
        live_res.events.iter().any(|event| matches!(
            event,
            SessionEvent::Targeted { client_id: 1, value }
                if value.get("name").and_then(Value::as_str) == Some("eof-reached")
                    && value.get("data") == Some(&Value::Bool(false))
        )),
        "ライブ配信でも eof_reached=true からの前進コマ送り命中で eof-reached=false を通知すること"
    );

    // 1b. ライブ配信中で表示キューが空の場合はシーク禁止経路（no-op success）へ進み、
    //     frame_cache_enabled == false・seek_seq・提示 PTS を維持する
    let live_empty_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-step")],
            request_id: Some(3),
        },
    );
    assert_eq!(live_empty_res.response.error, "success");
    assert!(!video_shared.is_frame_cache_enabled());
    assert_eq!(
        session.core.lock().expect("session core poisoned").seek_seq,
        initial_seek_seq.wrapping_add(1)
    );
    assert!(
        (video_shared
            .presented_pts_seconds()
            .expect("提示 PTS が維持されること")
            - target1)
            .abs()
            < 1e-6
    );

    // 2. VOD かつ eof_reached=false では seek_seq を進めつつ eof-reached 通知を出さない
    let target2 = target1 + interval;
    video_shared.push_test_frame_for_pacing(make_frame(target2));
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.is_live = false;
        core.duration = Some(5.0);
        core.eof_reached = false;
    }
    let vod_res_no_eof = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-step")],
            request_id: Some(4),
        },
    );
    assert_eq!(vod_res_no_eof.response.error, "success");
    assert_eq!(video_shared.queue_len(), 0);
    assert!(
        (video_shared
            .presented_pts_seconds()
            .expect("VOD 次フレームが提示されること")
            - target2)
            .abs()
            < 1e-6
    );
    assert_eq!(
        session.core.lock().expect("session core poisoned").seek_seq,
        initial_seek_seq.wrapping_add(2)
    );
    assert!(
        !vod_res_no_eof.events.iter().any(|event| matches!(
            event,
            SessionEvent::Targeted { client_id: 1, value }
                if value.get("name").and_then(Value::as_str) == Some("eof-reached")
        )),
        "eof_reached=false のときは eof-reached=false 通知を出さないこと"
    );

    // 3. VOD かつ eof_reached=true では seek_seq を進め eof_reached=false へ戻し通知する
    let target3 = target2 + interval;
    video_shared.push_test_frame_for_pacing(make_frame(target3));
    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.eof_reached = true;
    }
    session.window_link().set_session_eof_reached(true);
    let vod_res_eof = session.handle_command(
        1,
        CommandRequest {
            command: vec![Value::from("frame-step")],
            request_id: Some(5),
        },
    );
    assert_eq!(vod_res_eof.response.error, "success");
    assert_eq!(video_shared.queue_len(), 0);
    assert!(
        (video_shared
            .presented_pts_seconds()
            .expect("VOD 次フレームが提示されること")
            - target3)
            .abs()
            < 1e-6
    );
    {
        let core = session.core.lock().expect("session core poisoned");
        assert_eq!(core.seek_seq, initial_seek_seq.wrapping_add(3));
        assert!(!core.eof_reached);
    }
    assert!(!session.window_link().session_eof_reached());
    assert!(
        vod_res_eof.events.iter().any(|event| matches!(
            event,
            SessionEvent::Targeted { client_id: 1, value }
                if value.get("name").and_then(Value::as_str) == Some("eof-reached")
                    && value.get("data") == Some(&Value::Bool(false))
        )),
        "eof_reached=true からの前進コマ送りキャッシュ命中で eof-reached=false を通知すること"
    );
    session.stop_current_playback(true);
}

#[tokio::test]
async fn pr07_paused_session_handles_render_failure_on_state_notify_without_resume() {
    let session = session();
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        10.0,
    );
    session.finish_load(0, track, 10.0);
    let pause_res = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("pause"),
                Value::Bool(true),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(pause_res.response.error, "success");
    assert!(!session.position_notifier_active());

    let mut rx = session.subscribe();
    session.start_position_notifier();
    session
        .window_link()
        .report_render_failure("simulated gpu device lost".to_string());
    session.notify_state_change();

    let saw_error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Broadcast(value))
                    if value.get("event").and_then(Value::as_str) == Some("end-file")
                        && value.get("reason").and_then(Value::as_str) == Some("error") =>
                {
                    break true;
                }
                Ok(_) => continue,
                Err(_) => break false,
            }
        }
    })
    .await
    .expect("一時停止中でも状態通知経由でエラー終了が配信されること");
    assert!(saw_error);
    {
        let core = session.core.lock().expect("session core poisoned");
        assert!(core.pause, "エラー検知時に一時停止を解除しないこと");
        assert!(core.playback.is_none());
    }
    assert!(session.window_link().session_playback_error());
    session.request_shutdown();
}

#[test]
fn pr08_fallback_reload_skips_window_and_observer_updates_when_generation_stale() {
    let session = session();
    let obs_pause = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                serde_json::json!(1),
                Value::from("pause"),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(obs_pause.response.error, "success");
    let obs_cache = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("observe_property"),
                serde_json::json!(2),
                Value::from("paused-for-cache"),
            ],
            request_id: Some(2),
        },
    );
    assert_eq!(obs_cache.response.error, "success");

    {
        let mut core = session.core.lock().expect("session core poisoned");
        core.generation = 5;
        core.pause = true;
    }
    session.window_link().set_paused(true);
    session.sync_window_overlay_snapshot();

    let res = session.trigger_fallback_reload_for_test(
        "https://www.youtube.com/watch?v=stale".to_string(),
        4,
        true,
        true,
    );
    assert_eq!(res.response.error, "success");
    assert!(
        res.events.is_empty(),
        "旧世代 FallbackReload では observer イベントを送出しないこと"
    );
    assert!(session.window_link().overlay_snapshot().pause);
    let core = session.core.lock().expect("session core poisoned");
    assert_eq!(core.generation, 5);
    assert!(core.active_load_cancel.is_none());
}

#[test]
fn pr09_concurrent_volume_speed_pause_keep_core_playback_and_overlay_snapshot_consistent() {
    let session = session();
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        30.0,
    );
    session.finish_load(0, track, 30.0);

    let s_vol = Arc::clone(&session);
    let t_vol = std::thread::spawn(move || {
        for i in 0..200 {
            let v = (i * 3 % 150) as f64;
            let _ = s_vol.handle_command(
                1,
                CommandRequest {
                    command: vec![
                        Value::from("set_property"),
                        Value::from("volume"),
                        serde_json::json!(v),
                    ],
                    request_id: None,
                },
            );
        }
    });
    let s_spd = Arc::clone(&session);
    let t_spd = std::thread::spawn(move || {
        for i in 0..200 {
            let sp = 0.5 + (i % 8) as f64 * 0.5;
            let _ = s_spd.handle_command(
                2,
                CommandRequest {
                    command: vec![
                        Value::from("set_property"),
                        Value::from("speed"),
                        serde_json::json!(sp),
                    ],
                    request_id: None,
                },
            );
        }
    });
    let s_pause = Arc::clone(&session);
    let t_pause = std::thread::spawn(move || {
        for i in 0..200 {
            let _ = s_pause.handle_command(
                3,
                CommandRequest {
                    command: vec![
                        Value::from("set_property"),
                        Value::from("pause"),
                        Value::Bool(i % 2 == 0),
                    ],
                    request_id: None,
                },
            );
        }
    });
    t_vol.join().expect("volume thread");
    t_spd.join().expect("speed thread");
    t_pause.join().expect("pause thread");

    let (core_vol, core_spd, core_pause, playback) = {
        let core = session.core.lock().expect("session core poisoned");
        (
            core.volume,
            core.speed,
            core.pause,
            core.playback.clone().expect("playback attached"),
        )
    };
    let snap = session.window_link().overlay_snapshot();
    let ctrl = playback.control();
    assert_eq!(ctrl.volume, core_vol);
    assert_eq!(snap.volume, core_vol);
    assert_eq!(ctrl.speed, core_spd);
    assert_eq!(snap.speed, core_spd);
    assert_eq!(ctrl.paused, core_pause);
    assert_eq!(snap.pause, core_pause);
    assert_eq!(session.window_link().playback_paused(), core_pause);
    assert_eq!(session.window_link().playback_speed(), core_spd);
    session.stop_current_playback(true);
}

#[test]
fn pr09_finish_media_load_and_hdr_updates_apply_latest_core_state_atomically() {
    struct HandshakeNullSink {
        inner: NullAudioSink,
        entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl AudioSink for HandshakeNullSink {
        fn spec(&self) -> crate::model::AudioSpec {
            self.inner.spec()
        }

        fn start(
            &self,
            playback: Arc<PlaybackShared>,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            self.inner.start(playback, on_eof)
        }

        fn supports_output_device(&self, _device_name: &str) -> bool {
            true
        }

        fn start_on_device(
            &self,
            playback: Arc<PlaybackShared>,
            device_name: &str,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            if let Some(tx) = self.entered_tx.lock().expect("entered_tx poisoned").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().expect("release_rx poisoned").take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("release signal");
            }
            self.inner.start_on_device(playback, device_name, on_eof)
        }
    }

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let sink = Arc::new(HandshakeNullSink {
        inner: NullAudioSink::new(),
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
    });
    let session = Arc::new(PlayerSession::new(
        sink,
        true,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        3.0,
    );
    let media = LoadedMedia {
        audio_track: Some(track),
        streaming_audio: None,
        video: None,
        duration: 3.0,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "pr09-atomic".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: None,
    };

    let loader_session = Arc::clone(&session);
    let loader = std::thread::spawn(move || {
        loader_session.finish_media_load(0, media, 0.0, false, Vec::new());
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("start_on_device entered");

    for (prop, val) in [
        ("volume", serde_json::json!(42.0)),
        ("speed", serde_json::json!(2.0)),
        ("pause", Value::Bool(true)),
        ("mute", Value::Bool(true)),
    ] {
        let res = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("set_property"), Value::from(prop), val],
                request_id: None,
            },
        );
        assert_eq!(res.response.error, "success");
    }
    session.configure_hdr_options(ToneMapping::Mobius, true);

    release_tx.send(()).expect("release signal sent");
    loader.join().expect("loader join");

    let playback = session
        .core
        .lock()
        .expect("session core poisoned")
        .playback
        .clone()
        .expect("playback attached");
    let ctrl = playback.control();
    let snap = session.window_link().overlay_snapshot();
    assert_eq!(ctrl.volume, 42.0);
    assert_eq!(snap.volume, 42.0);
    assert_eq!(ctrl.speed, 2.0);
    assert_eq!(snap.speed, 2.0);
    assert_eq!(session.window_link().playback_speed(), 2.0);
    assert!(ctrl.paused);
    assert!(snap.pause);
    assert!(session.window_link().playback_paused());
    assert!(ctrl.muted);
    assert!(snap.mute);
    assert_eq!(
        session.window_link().hdr_options(),
        (ToneMapping::Mobius, true)
    );
    assert_eq!(
        session.window_link().media_title().as_deref(),
        Some("pr09-atomic")
    );
    session.stop_current_playback(true);
}

#[test]
fn pr10_set_property_volume_clamps_range_and_rejects_non_finite() {
    let session = session();
    let high = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("volume"),
                serde_json::json!(999.0),
            ],
            request_id: Some(1),
        },
    );
    assert_eq!(high.response.error, "success");
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(MAX_VOLUME_PERCENT))
    );

    let low = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("volume"),
                serde_json::json!(-50.0),
            ],
            request_id: Some(2),
        },
    );
    assert_eq!(low.response.error, "success");
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(0.0))
    );

    let invalid = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("volume"),
                Value::from("NaN"),
            ],
            request_id: Some(3),
        },
    );
    assert_ne!(invalid.response.error, "success");
    assert_eq!(
        session.property_value("volume"),
        Some(serde_json::json!(0.0))
    );
}

#[test]
fn pr10_new_with_ytdl_sanitizes_out_of_range_and_non_finite_volume() {
    let make = |volume: f64| {
        PlayerSession::new_with_ytdl(
            Arc::new(NullAudioSink::new()),
            true,
            volume,
            1.0,
            "auto".to_string(),
            YtdlOptions::default(),
        )
    };
    assert_eq!(
        make(500.0).property_value("volume"),
        Some(serde_json::json!(MAX_VOLUME_PERCENT))
    );
    assert_eq!(
        make(-20.0).property_value("volume"),
        Some(serde_json::json!(0.0))
    );
    for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(
            make(non_finite).property_value("volume"),
            Some(serde_json::json!(100.0))
        );
    }
}

#[test]
fn pr14_spawn_load_thread_failure_invokes_fail_load() {
    let session = session();
    let mut rx = session.subscribe();
    let generation = {
        let core = session.core.lock().expect("session core poisoned");
        core.generation
    };
    session.spawn_load_thread_with(
        generation,
        || {},
        |_task| Err(std::io::Error::other("simulated thread exhaustion")),
    );
    assert!(session.window_link().session_playback_error());
    let mut saw_error_end_file = false;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Broadcast(value) = event {
            if value.get("event").and_then(Value::as_str) == Some("end-file")
                && value.get("reason").and_then(Value::as_str) == Some("error")
            {
                saw_error_end_file = true;
            }
        }
    }
    assert!(
        saw_error_end_file,
        "スレッド起動失敗時に fail_load 経由で end-file(error) が送出されること"
    );
}

#[test]
fn pr15_on_eof_loop_spawn_failure_falls_back_to_finalize_eof_without_panic() {
    let session = session();
    let track = test_audio_track(
        crate::model::AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        2.0,
    );
    session.finish_load(0, track, 2.0);
    let (generation, audio_epoch) = {
        let core = session.core.lock().expect("session core poisoned");
        let playback = core.playback.as_ref().expect("playback");
        let epoch = playback.seek_epoch();
        // 終端到達済みの AudioClock 状態にする。
        let total = (2.0 * 48_000.0) as u64;
        playback.clock.seek_to(2.0, total);
        assert!(playback.is_eof());
        (core.generation, epoch)
    };
    session.spawn_loop_seek_with(generation, Some(audio_epoch), 0.0, 1.5, 0, |_task| {
        Err(std::io::Error::other("simulated loop thread failure"))
    });
    assert!(
        session
            .core
            .lock()
            .expect("session core poisoned")
            .eof_reached,
        "ループシークスレッド起動失敗時は finalize_eof へ退避し EOF を失わないこと"
    );
    session.stop_current_playback(true);
}

#[test]
fn pr17_spawn_manifest_load_works_outside_tokio_runtime() {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "Tokio ランタイム外で実行すること"
    );
    let session = session();
    let mut rx = session.subscribe();
    let manifest = StreamManifest {
        original_url: "https://www.youtube.com/watch?v=pr17".to_string(),
        title: "pr17".to_string(),
        duration_seconds: 0.0,
        is_live: false,
        raw_is_live: Some(false),
        raw_live_status: Some("not_live".to_string()),
        format_expression: "best".to_string(),
        selected_format_id: "0".to_string(),
        video: None,
        audio: None,
        subtitles: Vec::new(),
        expires_at_unix: None,
        resolution_args: Vec::new(),
    };
    session.spawn_manifest_load(0, manifest, 0.0, false);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_end_file_error = false;
    while Instant::now() < deadline {
        match rx.try_recv() {
            Ok(SessionEvent::Broadcast(value))
                if value.get("event").and_then(Value::as_str) == Some("end-file")
                    && value.get("reason").and_then(Value::as_str) == Some("error") =>
            {
                saw_end_file_error = true;
                break;
            }
            Ok(_) => continue,
            Err(broadcast::error::TryRecvError::Empty) => {
                std::thread::yield_now();
            }
            Err(_) => break,
        }
    }
    assert!(
        saw_end_file_error,
        "Tokio 外でも spawn_manifest_load が panic せずスレッド実行して fail_load へ到達すること"
    );
}

#[test]
fn pr18_recovery_progress_accumulates_advance_at_high_speed_up_to_16x() {
    let mut progress = StreamRetryRecoveryProgress::default();
    let start = Instant::now();
    assert!(!progress.note_active_tick(start, 0.0, 16.0, false));
    // dt=0.5s, speed=16.0 -> max_continuous = 0.5 * 16.0 * 2.0 + 0.5 = 16.5s
    // 16x で 0.5s 経過したときの進行 8.0s が切り捨てられず蓄積されること。
    let mut recovered = false;
    for step in 1..=121 {
        let now = start + Duration::from_millis(500 * step);
        let pos = 8.0 * step as f64;
        if progress.note_active_tick(now, pos, 16.0, false) {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "16x 再生時の連続進行量が上限クランプ 4x で棄却されず安定回復へ到達すること"
    );

    // 1 ステップで 16x の許容範囲（max_continuous=16.5s）を超える不連続ジャンプは除外される。
    let mut jump = StreamRetryRecoveryProgress::default();
    let t0 = Instant::now();
    assert!(!jump.note_active_tick(t0, 0.0, 16.0, false));
    assert!(!jump.note_active_tick(t0 + Duration::from_secs(60), 1000.0, 16.0, false));
}

#[test]
fn pr19_configure_cache_options_falls_back_to_default_on_non_finite_wheel_delta() {
    let session = session();
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        session.configure_cache_options(None, None, bad);
        assert_eq!(session.cache_options().2, 5.0);
    }
    session.configure_cache_options(None, None, 0.5);
    assert_eq!(session.cache_options().2, 1.0);
    session.configure_cache_options(None, None, 25.0);
    assert_eq!(session.cache_options().2, 20.0);
    session.configure_cache_options(None, None, 7.5);
    assert_eq!(session.cache_options().2, 7.5);
}

#[test]
fn d3d12va_05_session_set_and_get_hwdec_property() {
    let session = session();
    for mode in ["d3d12va", "d3d12va-copy"] {
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("hwdec"),
                    Value::from(mode),
                ],
                request_id: Some(10),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert_eq!(session.property_value("hwdec"), Some(Value::from(mode)));
    }
    let invalid = session.handle_command(
        1,
        CommandRequest {
            command: vec![
                Value::from("set_property"),
                Value::from("hwdec"),
                Value::from("d3d12va-invalid"),
            ],
            request_id: Some(11),
        },
    );
    assert_ne!(invalid.response.error, "success");
    assert_eq!(
        session.property_value("hwdec"),
        Some(Value::from("d3d12va-copy"))
    );
}

#[test]
fn wave2a_parse_stream_manifest_preserves_raw_live_fields() {
    let base = |is_live: Option<bool>, live_status: Option<&str>, duration: f64| {
        let mut obj = serde_json::json!({
            "title": "Raw Live Fields",
            "duration": duration,
            "requested_formats": [{
                "url": "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
                "vcodec": "avc1",
                "acodec": "none",
                "ext": "mp4",
                "protocol": "https"
            }]
        });
        if let Some(flag) = is_live {
            obj["is_live"] = serde_json::Value::Bool(flag);
        }
        if let Some(status) = live_status {
            obj["live_status"] = serde_json::Value::String(status.to_string());
        }
        crate::ytdl::parse_stream_manifest(
            &serde_json::to_vec(&obj).unwrap(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "best",
            vec![
                "--extractor-args".to_string(),
                "youtube:po_token=SECRET".to_string(),
            ],
        )
        .unwrap()
    };

    let vod = base(Some(false), Some("not_live"), 120.0);
    assert_eq!(vod.raw_is_live, Some(false));
    assert_eq!(vod.raw_live_status.as_deref(), Some("not_live"));
    assert!(!vod.is_live);

    let upcoming = base(Some(false), Some("is_upcoming"), 0.0);
    assert_eq!(upcoming.raw_is_live, Some(false));
    assert_eq!(upcoming.raw_live_status.as_deref(), Some("is_upcoming"));
    assert!(!upcoming.is_live);

    let missing = base(None, None, 120.0);
    assert_eq!(missing.raw_is_live, None);
    assert_eq!(missing.raw_live_status, None);
}

#[test]
fn wave2a_build_manifest_resolved_event_enforces_vod_security_and_size() {
    let make_vod = || StreamManifest {
        original_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
        title: "Sample VOD".to_string(),
        duration_seconds: 180.5,
        is_live: false,
        raw_is_live: Some(false),
        raw_live_status: Some("not_live".to_string()),
        format_expression: "bv*[height<=1080]+ba/b[height<=1080]".to_string(),
        selected_format_id: "137+251".to_string(),
        video: Some(crate::model::StreamSource {
            url: "https://rr1---sn-test.googlevideo.com/v?expire=9999999999".to_string(),
            format_id: "137".to_string(),
            protocol: "https".to_string(),
            extension: "mp4".to_string(),
            headers: Default::default(),
            codec: "avc1".to_string(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(60.0),
        }),
        audio: Some(crate::model::StreamSource {
            url: "https://rr1---sn-test.googlevideo.com/a?expire=9999999999".to_string(),
            format_id: "251".to_string(),
            protocol: "https".to_string(),
            extension: "webm".to_string(),
            headers: Default::default(),
            codec: "opus".to_string(),
            width: None,
            height: None,
            fps: None,
        }),
        subtitles: Vec::new(),
        expires_at_unix: Some(9999999999),
        resolution_args: vec!["youtube:po_token=SECRET_NEVER_LEAK".to_string()],
    };

    let vod = make_vod();
    let ev = super::media_load::build_manifest_resolved_event(&vod).expect("VOD event");
    let raw_str = serde_json::to_string(&ev).unwrap();
    assert!(!raw_str.contains("SECRET_NEVER_LEAK"));
    assert!(!raw_str.contains("resolution_args"));
    assert_eq!(ev["event"], "manifest-resolved");
    assert_eq!(
        ev["source_url"],
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
    );
    assert_eq!(
        ev["format_expression"],
        "bv*[height<=1080]+ba/b[height<=1080]"
    );
    assert_eq!(ev["manifest"]["raw_is_live"], false);
    assert_eq!(ev["manifest"]["video"]["ext"], "mp4");
    assert_eq!(ev["manifest"]["audio"]["ext"], "webm");

    // raw_is_live != Some(false) / is_upcoming / post_live / is_live / duration<=0 / HLS / http:// は拒否
    let mut m = make_vod();
    m.raw_is_live = None;
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    let mut m = make_vod();
    m.raw_is_live = Some(true);
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    for bad_status in ["is_upcoming", "post_live", "is_live"] {
        let mut m = make_vod();
        m.raw_live_status = Some(bad_status.to_string());
        assert!(super::media_load::build_manifest_resolved_event(&m).is_none());
    }

    let mut m = make_vod();
    m.duration_seconds = 0.0;
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    let mut m = make_vod();
    m.video.as_mut().unwrap().protocol = "m3u8_native".to_string();
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    let mut m = make_vod();
    m.video.as_mut().unwrap().url = "http://127.0.0.1/v.mp4".to_string();
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    let mut m = make_vod();
    m.video
        .as_mut()
        .unwrap()
        .headers
        .insert("X-Bad\r\nName".to_string(), "v".to_string());
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    // 字幕過大時は 64 / 0 件へ段階縮小し、256 KiB 未満に収める
    let mut m = make_vod();
    let big_sub = format!("https://www.youtube.com/sub/{}", "a".repeat(3000));
    m.subtitles = (0..120)
        .map(|i| crate::model::SubtitleStream {
            url: format!("{big_sub}/{i}.vtt"),
            language: format!("lang-{i:03}"),
            extension: "vtt".to_string(),
            automatic: false,
            headers: Default::default(),
        })
        .collect();
    let shrunk = super::media_load::build_manifest_resolved_event(&m).expect("shrunk event");
    let shrunk_bytes = serde_json::to_vec(&shrunk).unwrap().len();
    assert!(shrunk_bytes + 1 < crate::protocol::MAX_IPC_MANIFEST_LINE_BYTES);
    assert!(shrunk["manifest"]["subtitles"].as_array().unwrap().len() <= 64);

    // 映像 URL 自体が 256 KiB 超過時は送出しない
    let mut m = make_vod();
    m.video.as_mut().unwrap().url = format!(
        "https://rr1---sn-test.googlevideo.com/{}",
        "x".repeat(crate::protocol::MAX_IPC_MANIFEST_LINE_BYTES)
    );
    assert!(super::media_load::build_manifest_resolved_event(&m).is_none());

    // finish_media_load は manifest-resolved を file-loaded より先に送出する
    let session = session();
    let mut rx = session.subscribe();
    let media = LoadedMedia {
        audio_track: None,
        streaming_audio: None,
        video: None,
        duration: 180.5,
        is_live: false,
        live_pts_anchor: None,
        demux_reconnect: None,
        title: "Sample VOD".to_string(),
        subtitles: Vec::new(),
        resolved_manifest: Some(make_vod()),
    };
    session.finish_media_load(0, media, 0.0, false, Vec::new());
    let first = match rx.try_recv().expect("manifest-resolved") {
        SessionEvent::Broadcast(v) => v,
        other => panic!("unexpected event: {other:?}"),
    };
    let second = match rx.try_recv().expect("file-loaded") {
        SessionEvent::Broadcast(v) => v,
        other => panic!("unexpected event: {other:?}"),
    };
    assert_eq!(first["event"], "manifest-resolved");
    assert_eq!(second["event"], "file-loaded");
}

/// P1-SESS-01: `accumulate_wheel_frame_steps` の端数蓄積・方向反転破棄・
/// 上限クランプ（4）・非有限値/0.0 無視を検証する。
#[test]
fn p1_sess_01_accumulate_wheel_frame_steps_edge_cases() {
    let mut accum = 0.0;
    assert_eq!(super::accumulate_wheel_frame_steps(&mut accum, 0.4), (0, 0));
    assert_eq!(super::accumulate_wheel_frame_steps(&mut accum, 0.4), (0, 0));
    assert_eq!(super::accumulate_wheel_frame_steps(&mut accum, 0.4), (1, 1));
    assert!(
        (accum - 0.2).abs() < 1e-9,
        "remainder 0.2 should be kept, got {accum}"
    );

    // 方向反転で旧端数 (+0.2) を破棄してから新しい端数 (-0.4) を積む
    assert_eq!(
        super::accumulate_wheel_frame_steps(&mut accum, -0.4),
        (0, 0)
    );
    assert!(
        (accum - (-0.4)).abs() < 1e-9,
        "reversal should drop positive remainder, got {accum}"
    );
    assert_eq!(
        super::accumulate_wheel_frame_steps(&mut accum, -0.8),
        (-1, 1)
    );
    assert!((accum - (-0.2)).abs() < 1e-9);

    // 1 ドレイン上限 = 4（余剰ステップは持ち越さない）
    accum = 0.0;
    assert_eq!(
        super::accumulate_wheel_frame_steps(&mut accum, 10.0),
        (1, 4)
    );
    assert_eq!(accum, 0.0);
    assert_eq!(
        super::accumulate_wheel_frame_steps(&mut accum, -7.5),
        (-1, 4)
    );
    assert!((accum - (-0.5)).abs() < 1e-9);

    // 0.0 / NaN / Inf は蓄積を壊さず (0, 0) を返す
    assert_eq!(super::accumulate_wheel_frame_steps(&mut accum, 0.0), (0, 0));
    assert_eq!(
        super::accumulate_wheel_frame_steps(&mut accum, f64::NAN),
        (0, 0)
    );
    assert_eq!(
        super::accumulate_wheel_frame_steps(&mut accum, f64::INFINITY),
        (0, 0)
    );
    assert!((accum - (-0.5)).abs() < 1e-9);
}

/// P1-SESS-02: `WindowInputEvent::RequestScreenshot` が `player-action` Broadcast を送出すること。
#[test]
fn p1_sess_02_request_screenshot_broadcasts_player_action() {
    let session = session();
    let mut rx = session.subscribe();
    session
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::RequestScreenshot);
    session.process_window_input_events();

    match rx.try_recv().expect("screenshot broadcast event") {
        SessionEvent::Broadcast(val) => assert_eq!(
            val,
            serde_json::json!({ "event": "player-action", "action": "screenshot" })
        ),
        other => panic!("expected Broadcast player-action, got {other:?}"),
    }
    assert!(rx.try_recv().is_err());
}

/// P1-SESS-03: 一時停止中マウスホイールコマ送り、再生中・映像未ロード時・`↑`/`↓` キーの音量調整、
/// 世代不一致・再開時の蓄積リセット、および EOF 前進スキップ/後退許可を検証する。
#[test]
fn p1_sess_03_paused_wheel_frame_steps_and_volume_fallback() {
    // 1) 映像未ロードかつ一時停止中でも MouseWheelTicks は音量調整へフォールバックする
    let unloaded = session();
    {
        let mut core = crate::sync::lock_or_recover(&unloaded.core);
        core.pause = true;
        core.volume = 50.0;
    }
    unloaded
        .window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(1.0));
    unloaded.process_window_input_events();
    assert_eq!(
        unloaded.property_value("volume"),
        Some(serde_json::json!(55.0))
    );

    // 2) 映像ありのケース
    let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
    let (_temp, sess) = session_with_sar_video();
    let initial_vol = sess
        .property_value("volume")
        .and_then(|v| v.as_f64())
        .expect("volume");

    // 2a) 再生中の MouseWheelTicks は音量を変更し一時停止しない
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(-1.0));
    sess.process_window_input_events();
    assert_eq!(sess.property_value("pause"), Some(Value::Bool(false)));
    let vol_after_play_wheel = sess
        .property_value("volume")
        .and_then(|v| v.as_f64())
        .expect("volume");
    assert_eq!(vol_after_play_wheel, initial_vol - 5.0);

    // 2b) 一時停止直後の MouseWheelTicks は前進コマ送りになり音量は変わらない
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::TogglePause);
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(1.0));
    sess.process_window_input_events();
    assert_eq!(sess.property_value("pause"), Some(Value::Bool(true)));
    assert_eq!(
        sess.property_value("volume").and_then(|v| v.as_f64()),
        Some(vol_after_play_wheel)
    );
    let forward = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .expect("time-pos after forward step");
    assert!(
        forward > 0.0,
        "paused wheel up should step forward: {forward}"
    );

    // 2c) 一時停止中の下ホイールは後退コマ送りになり音量は変わらない
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(-1.0));
    sess.process_window_input_events();
    let backward = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .expect("time-pos after backward step");
    assert!(
        backward < forward,
        "paused wheel down should step back: forward={forward}, backward={backward}"
    );
    assert_eq!(
        sess.property_value("volume").and_then(|v| v.as_f64()),
        Some(vol_after_play_wheel)
    );

    // 2d) 一時停止中でも AdjustVolumeTicks (↑/↓ キー) は引き続き音量調整する
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(1.0));
    sess.process_window_input_events();
    assert_eq!(
        sess.property_value("volume").and_then(|v| v.as_f64()),
        Some(vol_after_play_wheel + 5.0)
    );

    // 2e) 世代不一致で蓄積がリセットされること
    {
        let mut core = crate::sync::lock_or_recover(&sess.core);
        core.frame_step_wheel_accum = 0.8;
        core.frame_step_wheel_generation = core.generation.wrapping_sub(1);
    }
    let pos_before_gen = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap();
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(0.4));
    sess.process_window_input_events();
    let pos_after_gen = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap();
    assert_eq!(
        pos_after_gen, pos_before_gen,
        "stale accum from previous generation must be cleared before accumulating 0.4"
    );
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert!((core.frame_step_wheel_accum - 0.4).abs() < 1e-9);
        assert_eq!(core.frame_step_wheel_generation, core.generation);
    }

    // 2f) 再開時（窓入力および IPC set_property）に蓄積がリセットされること
    sess.apply_pause_from_window_input(Some(false));
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert_eq!(core.frame_step_wheel_accum, 0.0);
    }
    let _ = sess.set_property("pause", Value::Bool(true), None);
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(0.6));
    sess.process_window_input_events();
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert!((core.frame_step_wheel_accum - 0.6).abs() < 1e-9);
    }
    let _ = sess.set_property("pause", Value::Bool(false), None);
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert_eq!(
            core.frame_step_wheel_accum, 0.0,
            "IPC set_property(pause=false) must clear wheel frame-step accumulator"
        );
    }

    // 2f-2) シーク・コマ送り・ライブ復帰の各窓入力境界でも蓄積がリセットされること
    let _ = sess.set_property("pause", Value::Bool(true), None);
    for boundary in [
        crate::window::WindowInputEvent::SilentFrameStep,
        crate::window::WindowInputEvent::SilentFrameBackStep,
        crate::window::WindowInputEvent::JumpToLive,
        crate::window::WindowInputEvent::SeekAbsolute(0.2),
        crate::window::WindowInputEvent::SeekRelative(0.1),
    ] {
        {
            let mut core = crate::sync::lock_or_recover(&sess.core);
            core.pause = true;
            core.eof_reached = false;
            core.frame_step_wheel_accum = 0.6;
        }
        sess.window_link().push_input_event(boundary);
        sess.process_window_input_events();
        let core = crate::sync::lock_or_recover(&sess.core);
        assert_eq!(
            core.frame_step_wheel_accum, 0.0,
            "boundary {boundary:?} must clear wheel frame-step accumulator"
        );
    }

    // 2f-3) [MouseWheelTicks(1.0), RequestScreenshot, MouseWheelTicks(1.0)] の因果順を保って処理すること
    {
        let mut core = crate::sync::lock_or_recover(&sess.core);
        core.pause = true;
        core.eof_reached = false;
        core.frame_step_wheel_accum = 0.0;
    }
    let _ = sess.observe_property(42, 1, "time-pos", None);
    let mut rx_order = sess.subscribe();
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(1.0));
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::RequestScreenshot);
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(1.0));
    sess.process_window_input_events();
    let mut shot_idx = None;
    let mut time_pos_indices = Vec::new();
    let mut idx = 0usize;
    while let Ok(ev) = rx_order.try_recv() {
        match ev {
            SessionEvent::Broadcast(val) if val["event"] == "player-action" => {
                shot_idx = Some(idx);
            }
            SessionEvent::Targeted { value, .. }
                if value["event"] == "property-change" && value["name"] == "time-pos" =>
            {
                time_pos_indices.push(idx);
            }
            _ => {}
        }
        idx += 1;
    }
    let shot_idx = shot_idx.expect("player-action broadcast expected");
    assert!(
        time_pos_indices.iter().any(|&i| i < shot_idx)
            && time_pos_indices.iter().any(|&i| i > shot_idx),
        "expected player-action between frame steps: shot_idx={shot_idx}, time_pos_indices={time_pos_indices:?}"
    );
    let _ = sess.unobserve_property(42, 1, None);

    // 2g) EOF 到達済みかつキュー空のとき前進スキップ、後退許可
    sess.apply_pause_from_window_input(Some(true));
    let video_shared = {
        let core = crate::sync::lock_or_recover(&sess.core);
        core.video.as_ref().unwrap().shared().clone()
    };
    let eof_pos = sess
        .property_value("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let pos_at_eof = (eof_pos - 0.05).max(0.1);
    let _ = sess.seek_to(pos_at_eof, None);
    let eof_deadline = Instant::now() + Duration::from_secs(4);
    while !video_shared.is_eof() {
        assert!(Instant::now() < eof_deadline, "wait for decoder EOF");
        video_shared.clear_queue_keep_cache();
        std::thread::sleep(Duration::from_millis(5));
    }
    {
        let mut core = crate::sync::lock_or_recover(&sess.core);
        core.eof_reached = true;
        core.pause = true;
        video_shared.clear_queue_keep_cache();
    }
    assert_eq!(video_shared.queue_len(), 0);
    let before_skip = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap();
    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(1.0));
    sess.process_window_input_events();
    let after_skip = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap();
    assert_eq!(
        after_skip, before_skip,
        "EOF with empty queue must skip forward wheel frame step"
    );

    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(4.5));
    sess.process_window_input_events();
    let after_burst_skip = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap();
    assert_eq!(
        after_burst_skip, before_skip,
        "EOF with empty queue must skip multi-step forward wheel burst"
    );
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert_eq!(core.frame_step_wheel_accum, 0.0);
    }

    sess.window_link()
        .push_input_event(crate::window::WindowInputEvent::MouseWheelTicks(-1.0));
    sess.process_window_input_events();
    let after_back = sess
        .property_value("time-pos")
        .and_then(|v| v.as_f64())
        .unwrap();
    assert!(
        after_back < before_skip,
        "EOF with empty queue must still allow backward wheel frame step: before={before_skip}, after={after_back}"
    );

    // 2h) frame_step_if_paused: 並行再開・世代更新・EOF 前進時は pause を true へ戻さず None を返す
    let cur_gen = {
        let mut core = crate::sync::lock_or_recover(&sess.core);
        core.pause = false;
        core.eof_reached = false;
        core.frame_step_wheel_accum = 0.6;
        core.generation
    };
    assert!(sess.frame_step_if_paused(1, cur_gen).is_none());
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert!(
            !core.pause,
            "frame_step_if_paused must not force-pause active playback"
        );
        assert_eq!(core.frame_step_wheel_accum, 0.0);
    }

    let stale_gen = cur_gen.wrapping_sub(1);
    {
        let mut core = crate::sync::lock_or_recover(&sess.core);
        core.pause = true;
        core.frame_step_wheel_accum = 0.4;
    }
    assert!(sess.frame_step_if_paused(1, stale_gen).is_none());
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert!(core.pause);
        assert!((core.frame_step_wheel_accum - 0.4).abs() < 1e-9);
    }
    {
        let mut core = crate::sync::lock_or_recover(&sess.core);
        core.pause = false;
    }
    assert!(sess.frame_step_if_paused(1, stale_gen).is_none());
    {
        let core = crate::sync::lock_or_recover(&sess.core);
        assert!(
            !core.pause,
            "frame_step_if_paused must not force-pause a newer generation"
        );
        assert_eq!(core.frame_step_wheel_accum, 0.0);
    }
}

/// OVM-AUDIO-01: NullAudioSink 空列挙、遅延非同期列挙＋M5 state_wake_notify 限定起床、
/// rev 照合、SelectAudioDeviceAuto、および列挙スレッドパニック時の RAII Drop 復旧を検証する。
#[test]
fn ovm_audio_01_lazy_enum_rev_guard_null_sink_and_panic_recovery() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    struct FakeEnumSink {
        devices: Vec<(String, String)>,
        panic_on_list: AtomicBool,
        calls: AtomicUsize,
    }

    impl crate::audio::AudioSink for FakeEnumSink {
        fn spec(&self) -> crate::model::AudioSpec {
            crate::model::AudioSpec::null_default()
        }

        fn start(
            &self,
            _playback: Arc<crate::audio::PlaybackShared>,
            _on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<crate::audio::AudioSinkHandle, crate::error::YtbError> {
            Err(crate::error::YtbError::InvalidInput("stub".to_string()))
        }

        fn supports_output_device(&self, device_name: &str) -> bool {
            device_name == "auto" || self.devices.iter().any(|(n, _)| n == device_name)
        }

        fn list_output_devices(&self) -> Vec<(String, String)> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self.panic_on_list.load(Ordering::Acquire) {
                panic!("injected audio enum panic");
            }
            self.devices.clone()
        }
    }

    // 1) NullAudioSink は常に空ベクタ
    let null_sink = crate::audio::NullAudioSink::new();
    assert!(crate::audio::AudioSink::list_output_devices(&null_sink).is_empty());

    // 2) パニック注入時に RAII Drop ガードが loading=false / in_flight=false を復旧すること
    let sink = Arc::new(FakeEnumSink {
        devices: vec![("dev-a".to_string(), "Device A".to_string())],
        panic_on_list: AtomicBool::new(true),
        calls: AtomicUsize::new(0),
    });
    let session = PlayerSession::new(
        Arc::clone(&sink) as Arc<dyn crate::audio::AudioSink>,
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let link = session.window_link();
    let wake_count = Arc::new(AtomicUsize::new(0));
    let state_done = Arc::new((Mutex::new(0usize), Condvar::new()));
    let wake_cb = Arc::clone(&wake_count);
    let state_cb = Arc::clone(&state_done);
    link.set_wake_notify(Some(Arc::new(move || {
        wake_cb.fetch_add(1, Ordering::AcqRel);
    })));
    link.set_state_wake_notify(Some(Arc::new(move || {
        let (lock, cv) = &*state_cb;
        let mut g = crate::sync::lock_or_recover(lock);
        *g += 1;
        cv.notify_all();
    })));

    let wait_state_count = |target: usize| {
        let (lock, cv) = &*state_done;
        let mut g = crate::sync::lock_or_recover(lock);
        while *g < target {
            let (next, res) = crate::sync::wait_timeout_or_recover(cv, g, Duration::from_secs(5));
            g = next;
            assert!(
                !res.timed_out(),
                "timed out waiting for state wake {target}"
            );
        }
    };

    link.push_input_event(crate::window::WindowInputEvent::RefreshAudioDevices);
    session.process_window_input_events();
    // loading=true (1) -> panic drop loading=false (2)
    wait_state_count(2);
    let snap_after_panic = link.overlay_snapshot();
    assert!(!snap_after_panic.audio_devices_loading);
    assert!(!snap_after_panic.audio_devices_loaded);
    assert!(!session.audio_enum_in_flight.load(Ordering::Acquire));
    assert_eq!(wake_count.load(Ordering::Acquire), 0);

    // 3) 復旧後の再列挙が成功し rev が進むこと
    sink.panic_on_list.store(false, Ordering::Release);
    link.push_input_event(crate::window::WindowInputEvent::RefreshAudioDevices);
    session.process_window_input_events();
    // loading=true (3) -> finished loading=false (4)
    wait_state_count(4);
    let snap_ok = link.overlay_snapshot();
    assert!(snap_ok.audio_devices_loaded);
    assert!(!snap_ok.audio_devices_loading);
    assert_eq!(snap_ok.audio_devices_rev, 1);
    assert_eq!(snap_ok.audio_devices.len(), 1);
    assert_eq!(snap_ok.audio_devices[0].name, "dev-a");
    assert_eq!(wake_count.load(Ordering::Acquire), 0);

    // 4) rev 不一致は無視、一致は反映、auto 復帰も反映
    link.push_input_event(crate::window::WindowInputEvent::SelectAudioDevice { rev: 99, index: 0 });
    session.process_window_input_events();
    assert_eq!(link.overlay_snapshot().audio_device, "auto");

    link.push_input_event(crate::window::WindowInputEvent::SelectAudioDevice { rev: 1, index: 0 });
    session.process_window_input_events();
    assert_eq!(link.overlay_snapshot().audio_device, "dev-a");

    link.push_input_event(crate::window::WindowInputEvent::SelectAudioDeviceAuto);
    session.process_window_input_events();
    assert_eq!(link.overlay_snapshot().audio_device, "auto");
}

/// OVM-AB-01: CycleAbLoop のライブ/未ロード no-op、同位置拒否、逆順正規化、解除、
/// observer 通知、および WindowOverlaySnapshot 同期を検証する。
#[test]
fn ovm_ab_01_cycle_ab_loop_normalization_epsilon_live_and_observers() {
    let sink = Arc::new(crate::audio::NullAudioSink::new());
    let session = PlayerSession::new(sink, true, 100.0, 1.0, "auto".to_string());
    let mut rx = session.subscribe();
    let _ = session.observe_property(1, 10, "ab-loop-a", None);
    let _ = session.observe_property(1, 11, "ab-loop-b", None);

    // 未ロード時は no-op
    session.cycle_ab_loop_from_window_input();
    assert_eq!(session.window_link().overlay_snapshot().ab_loop_a, None);

    // ライブ時は no-op
    {
        let mut core = crate::sync::lock_or_recover(&session.core);
        core.is_live = true;
        core.duration = Some(120.0);
        core.fallback_base = 15.0;
        core.fallback_started = Instant::now();
        core.pause = true;
        core.video = None;
    }
    session.cycle_ab_loop_from_window_input();
    assert_eq!(session.window_link().overlay_snapshot().ab_loop_a, None);

    // VOD 再生可能状態を PlaybackShared で用意（start_seconds で任意時刻を設定）
    let track = crate::model::AudioTrack {
        spec: crate::model::AudioSpec::null_default(),
        samples: vec![0.0f32; 48000],
        duration: 120.0,
        title: "ab-test".to_string(),
    };
    let set_pos = |sec: f64| {
        let playback = crate::audio::PlaybackShared::new(
            track.clone(),
            crate::model::PlaybackControl::new(true, 100.0),
            sec,
        );
        let mut core = crate::sync::lock_or_recover(&session.core);
        core.is_live = false;
        core.duration = Some(120.0);
        core.playback = Some(playback);
        core.video = None;
        core.pause = true;
    };
    set_pos(20.0);
    session.cycle_ab_loop_from_window_input();
    let snap1 = session.window_link().overlay_snapshot();
    assert_eq!(snap1.ab_loop_a, Some(20.0));
    assert_eq!(snap1.ab_loop_b, None);

    // 2) 同位置 (< 1e-3) は拒否して A 維持
    set_pos(20.0005);
    session.cycle_ab_loop_from_window_input();
    let snap_rej = session.window_link().overlay_snapshot();
    assert_eq!(snap_rej.ab_loop_a, Some(20.0));
    assert_eq!(snap_rej.ab_loop_b, None);

    // 3) 逆順 (pos = 10.0 < a = 20.0) は (10.0, 20.0) へ正規化
    set_pos(10.0);
    session.cycle_ab_loop_from_window_input();
    let snap2 = session.window_link().overlay_snapshot();
    assert_eq!(snap2.ab_loop_a, Some(10.0));
    assert_eq!(snap2.ab_loop_b, Some(20.0));

    // 4) 解除
    set_pos(15.0);
    session.cycle_ab_loop_from_window_input();
    let snap3 = session.window_link().overlay_snapshot();
    assert_eq!(snap3.ab_loop_a, None);
    assert_eq!(snap3.ab_loop_b, None);

    // 5) 順方向 (pos = 30.0 -> 45.0)
    set_pos(30.0);
    session.cycle_ab_loop_from_window_input();
    set_pos(45.0);
    session.cycle_ab_loop_from_window_input();
    let snap4 = session.window_link().overlay_snapshot();
    assert_eq!(snap4.ab_loop_a, Some(30.0));
    assert_eq!(snap4.ab_loop_b, Some(45.0));

    // observer 通知が届いていること
    let mut saw_a = false;
    let mut saw_b = false;
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::Targeted { value, .. } = ev {
            match value.get("name").and_then(Value::as_str) {
                Some("ab-loop-a") => saw_a = true,
                Some("ab-loop-b") => saw_b = true,
                _ => {}
            }
        }
    }
    assert!(saw_a && saw_b, "ab-loop-a / ab-loop-b observers must fire");
}

/// OVM-AUDIO-02: AudioEnumGuard::finish_with 後の遅延 Drop が後続の別列挙の
/// in_flight / audio_devices_loading を上書きしないことを検証する。
#[test]
fn ovm_audio_02_completed_guard_drop_does_not_clobber_next_enumeration() {
    use std::sync::atomic::Ordering;

    let link = Arc::new(crate::window::WindowPlaybackLink::new());
    let in_flight = Arc::new(std::sync::atomic::AtomicBool::new(true));
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_loading = true;
    });

    let mut guard = super::AudioEnumGuard {
        in_flight: Arc::clone(&in_flight),
        window_link: Arc::clone(&link),
        completed: false,
    };
    guard.finish_with(vec![crate::model::OverlayAudioDevice {
        name: "dev-1".to_string(),
        description: "Device 1".to_string(),
    }]);
    assert!(!in_flight.load(Ordering::Acquire));
    assert!(!link.overlay_snapshot().audio_devices_loading);
    assert!(guard.completed);

    // 後続の別スレッド B が同じ in_flight と loading=true を獲得した直後に A の Drop が走る状況
    in_flight.store(true, Ordering::Release);
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_loading = true;
    });
    drop(guard);
    assert!(
        in_flight.load(Ordering::Acquire),
        "完了済みガードの Drop が後続スレッドの in_flight を解除してはならない"
    );
    assert!(
        link.overlay_snapshot().audio_devices_loading,
        "完了済みガードの Drop が後続スレッドの loading 表示を消してはならない"
    );

    // 未完了のまま Drop したガードは確実に両方解除すること
    let uncompleted = super::AudioEnumGuard {
        in_flight: Arc::clone(&in_flight),
        window_link: Arc::clone(&link),
        completed: false,
    };
    drop(uncompleted);
    assert!(!in_flight.load(Ordering::Acquire));
    assert!(!link.overlay_snapshot().audio_devices_loading);
}

/// OVM-AB-02: WindowInputEvent::CycleAbLoop 経由で非有限値（NaN / ±Inf）を拒否し、
/// 負位置を 0.0 へクランプすることを検証する。
#[test]
fn ovm_ab_02_cycle_ab_loop_via_input_event_rejects_non_finite_and_clamps_negative() {
    let _guard = FFMPEG_DECODE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (_temp, session) = session_with_sar_video();
    let link = session.window_link();

    let set_fallback = |base: f64, duration: Option<f64>| {
        let mut core = crate::sync::lock_or_recover(&session.core);
        core.is_live = false;
        core.duration = duration;
        core.playback = None;
        core.pause = true;
        core.fallback_base = base;
        core.fallback_started = Instant::now();
        core.ab_loop_a = None;
        core.ab_loop_b = None;
        drop(core);
        session.sync_window_overlay_snapshot();
    };

    // 非有限値（NaN / +Inf / -Inf）は process_window_input_events 経由でも拒否され no-op であること
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        set_fallback(bad, None);
        link.push_input_event(crate::window::WindowInputEvent::CycleAbLoop);
        session.process_window_input_events();
        let snap = link.overlay_snapshot();
        assert_eq!(snap.ab_loop_a, None, "bad={bad:?} must be rejected");
        assert_eq!(snap.ab_loop_b, None, "bad={bad:?} must be rejected");
    }

    // 負の fallback_base は 0.0 へクランプされ、2 回目で正位置へ進むこと
    set_fallback(-1.5, Some(120.0));
    link.push_input_event(crate::window::WindowInputEvent::CycleAbLoop);
    session.process_window_input_events();
    let snap = link.overlay_snapshot();
    assert_eq!(snap.ab_loop_a, Some(0.0));
    assert_eq!(snap.ab_loop_b, None);

    {
        let mut core = crate::sync::lock_or_recover(&session.core);
        core.fallback_base = 12.5;
        core.fallback_started = Instant::now();
    }
    link.push_input_event(crate::window::WindowInputEvent::CycleAbLoop);
    session.process_window_input_events();
    let snap2 = link.overlay_snapshot();
    assert_eq!(snap2.ab_loop_a, Some(0.0));
    assert_eq!(snap2.ab_loop_b, Some(12.5));
}

/// OVM-AUDIO-03: 列挙スレッドの正常完了・パニック巻き戻しの双方で AudioSink の Drop が
/// AudioEnumGuard の解放・完了通知より先に完了すること、および停止済みセッションでは
/// 列挙スレッドを起動しないことを検証する。
#[test]
fn ovm_audio_03_enum_thread_drops_sink_before_guard_and_respects_shutdown() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    struct DropOrderSink {
        entered: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
        events: Arc<Mutex<Vec<&'static str>>>,
        state: OnceLock<(Arc<AtomicBool>, Arc<crate::window::WindowPlaybackLink>)>,
        saw_active_on_drop: Arc<(AtomicBool, AtomicBool)>,
        calls: Arc<AtomicUsize>,
        panic_on_list: bool,
    }

    impl crate::audio::AudioSink for DropOrderSink {
        fn spec(&self) -> crate::model::AudioSpec {
            crate::model::AudioSpec::null_default()
        }

        fn start(
            &self,
            _playback: Arc<crate::audio::PlaybackShared>,
            _on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<crate::audio::AudioSinkHandle, crate::error::YtbError> {
            Err(crate::error::YtbError::InvalidInput("stub".to_string()))
        }

        fn list_output_devices(&self) -> Vec<(String, String)> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            {
                let (lock, cv) = &*self.entered;
                let mut entered = crate::sync::lock_or_recover(lock);
                *entered = true;
                cv.notify_all();
            }
            {
                let (lock, cv) = &*self.release;
                let mut released = crate::sync::lock_or_recover(lock);
                while !*released {
                    let (next, res) =
                        crate::sync::wait_timeout_or_recover(cv, released, Duration::from_secs(5));
                    released = next;
                    assert!(!res.timed_out(), "timed out waiting for release signal");
                }
            }
            if self.panic_on_list {
                panic!("injected drop order panic");
            }
            vec![("dev-1".to_string(), "Device 1".to_string())]
        }
    }

    impl Drop for DropOrderSink {
        fn drop(&mut self) {
            if let Some((in_flight, link)) = self.state.get() {
                self.saw_active_on_drop
                    .0
                    .store(in_flight.load(Ordering::Acquire), Ordering::Release);
                self.saw_active_on_drop.1.store(
                    link.overlay_snapshot().audio_devices_loading,
                    Ordering::Release,
                );
                crate::sync::lock_or_recover(&self.events).push("sink_dropped");
            }
        }
    }

    for panic_on_list in [false, true] {
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let saw_active_on_drop = Arc::new((AtomicBool::new(false), AtomicBool::new(false)));
        let calls = Arc::new(AtomicUsize::new(0));
        let sink = Arc::new(DropOrderSink {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            events: Arc::clone(&events),
            state: OnceLock::new(),
            saw_active_on_drop: Arc::clone(&saw_active_on_drop),
            calls: Arc::clone(&calls),
            panic_on_list,
        });
        let session = PlayerSession::new(
            Arc::clone(&sink) as Arc<dyn crate::audio::AudioSink>,
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let in_flight = Arc::clone(&session.audio_enum_in_flight);
        let link = session.window_link();
        let _ = sink.state.set((Arc::clone(&in_flight), Arc::clone(&link)));

        let state_done = Arc::new((Mutex::new(0usize), Condvar::new()));
        let state_cb = Arc::clone(&state_done);
        let events_cb = Arc::clone(&events);
        let in_flight_cb = Arc::clone(&in_flight);
        link.set_state_wake_notify(Some(Arc::new(move || {
            if !in_flight_cb.load(Ordering::Acquire) {
                crate::sync::lock_or_recover(&events_cb).push("guard_released");
            }
            let (lock, cv) = &*state_cb;
            let mut g = crate::sync::lock_or_recover(lock);
            *g += 1;
            cv.notify_all();
        })));

        link.push_input_event(crate::window::WindowInputEvent::RefreshAudioDevices);
        session.process_window_input_events();

        {
            let (lock, cv) = &*entered;
            let mut g = crate::sync::lock_or_recover(lock);
            while !*g {
                let (next, res) =
                    crate::sync::wait_timeout_or_recover(cv, g, Duration::from_secs(5));
                g = next;
                assert!(!res.timed_out(), "timed out waiting for enum thread entry");
            }
        }

        // 列挙スレッドが唯一の Arc<dyn AudioSink> 所有者になるよう呼び出し側参照を解放する。
        drop(sink);
        drop(session);

        {
            let (lock, cv) = &*release;
            let mut g = crate::sync::lock_or_recover(lock);
            *g = true;
            cv.notify_all();
        }

        {
            let (lock, cv) = &*state_done;
            let mut g = crate::sync::lock_or_recover(lock);
            while *g < 2 {
                let (next, res) =
                    crate::sync::wait_timeout_or_recover(cv, g, Duration::from_secs(5));
                g = next;
                assert!(
                    !res.timed_out(),
                    "timed out waiting for guard completion (panic_on_list={panic_on_list})"
                );
            }
        }

        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert!(!in_flight.load(Ordering::Acquire));
        assert!(!link.overlay_snapshot().audio_devices_loading);
        assert!(
            saw_active_on_drop.0.load(Ordering::Acquire),
            "sink drop must occur before in_flight is cleared (panic_on_list={panic_on_list})"
        );
        assert!(
            saw_active_on_drop.1.load(Ordering::Acquire),
            "sink drop must occur before audio_devices_loading is cleared (panic_on_list={panic_on_list})"
        );
        assert_eq!(
            *crate::sync::lock_or_recover(&events),
            vec!["sink_dropped", "guard_released"],
            "panic_on_list={panic_on_list}"
        );
        assert_eq!(
            link.overlay_snapshot().audio_devices_loaded,
            !panic_on_list,
            "panic_on_list={panic_on_list}"
        );
    }

    // 停止済みセッションでは loading 更新・スレッド起動・列挙呼び出しを行わない。
    let calls = Arc::new(AtomicUsize::new(0));
    let sink = Arc::new(DropOrderSink {
        entered: Arc::new((Mutex::new(false), Condvar::new())),
        release: Arc::new((Mutex::new(true), Condvar::new())),
        events: Arc::new(Mutex::new(Vec::new())),
        state: OnceLock::new(),
        saw_active_on_drop: Arc::new((AtomicBool::new(false), AtomicBool::new(false))),
        calls: Arc::clone(&calls),
        panic_on_list: false,
    });
    let session = PlayerSession::new(
        Arc::clone(&sink) as Arc<dyn crate::audio::AudioSink>,
        true,
        100.0,
        1.0,
        "auto".to_string(),
    );
    let link = session.window_link();
    let state_wakes = Arc::new(AtomicUsize::new(0));
    let state_wakes_cb = Arc::clone(&state_wakes);
    link.set_state_wake_notify(Some(Arc::new(move || {
        state_wakes_cb.fetch_add(1, Ordering::AcqRel);
    })));
    session.request_shutdown();
    link.push_input_event(crate::window::WindowInputEvent::RefreshAudioDevices);
    session.process_window_input_events();
    assert_eq!(calls.load(Ordering::Acquire), 0);
    assert!(!session.audio_enum_in_flight.load(Ordering::Acquire));
    assert!(!link.overlay_snapshot().audio_devices_loading);
    assert_eq!(state_wakes.load(Ordering::Acquire), 0);
}

/// OVM-AUDIO-04: AudioEnumGuard::drop が overlay_snapshot ロック保持中に in_flight を
/// 先行解放せず、loading=false 更新と同一ロック内で解放すること（後続列挙の上書き防止）、
/// および停止済みリンクでの Drop が起床通知なしで in_flight のみ解除することを検証する。
#[test]
fn ovm_audio_04_guard_drop_releases_under_lock_and_respects_shutdown() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    // 1) ロック保持中に uncompleted ガードを Drop しても、ロック解放まで in_flight が維持されること。
    let link = Arc::new(crate::window::WindowPlaybackLink::new());
    let in_flight = Arc::new(AtomicBool::new(true));
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_loading = true;
    });
    let start_drop = Arc::new((Mutex::new(false), Condvar::new()));
    let start_drop_bg = Arc::clone(&start_drop);
    let drop_ready = Arc::new((Mutex::new(false), Condvar::new()));
    let drop_ready_bg = Arc::clone(&drop_ready);
    let guard = super::AudioEnumGuard {
        in_flight: Arc::clone(&in_flight),
        window_link: Arc::clone(&link),
        completed: false,
    };
    let dropper = std::thread::spawn(move || {
        {
            let (lock, cv) = &*drop_ready_bg;
            let mut ready = crate::sync::lock_or_recover(lock);
            *ready = true;
            cv.notify_all();
        }
        {
            let (lock, cv) = &*start_drop_bg;
            let mut go = crate::sync::lock_or_recover(lock);
            while !*go {
                let (next, res) =
                    crate::sync::wait_timeout_or_recover(cv, go, Duration::from_secs(5));
                go = next;
                assert!(!res.timed_out(), "timed out waiting for drop trigger");
            }
        }
        drop(guard);
    });

    {
        let (lock, cv) = &*drop_ready;
        let mut ready = crate::sync::lock_or_recover(lock);
        while !*ready {
            let (next, res) =
                crate::sync::wait_timeout_or_recover(cv, ready, Duration::from_secs(5));
            ready = next;
            assert!(!res.timed_out(), "timed out waiting for dropper thread");
        }
    }

    let idle_cv = Condvar::new();
    let idle_lock = Mutex::new(false);
    link.update_overlay_snapshot_state_changed(|snap| {
        {
            let (lock, cv) = &*start_drop;
            let mut go = crate::sync::lock_or_recover(lock);
            *go = true;
            cv.notify_all();
        }
        // 修正前の swap(false) 先行解放ならロック保持中に in_flight が false へ落ちる。
        let g = crate::sync::lock_or_recover(&idle_lock);
        let _ = crate::sync::wait_timeout_or_recover(&idle_cv, g, Duration::from_millis(50));
        assert!(
            in_flight.load(Ordering::Acquire),
            "AudioEnumGuard::drop must not release in_flight before clearing audio_devices_loading"
        );
        assert!(snap.audio_devices_loading);
    });

    dropper.join().expect("dropper thread panicked");
    assert!(!in_flight.load(Ordering::Acquire));
    assert!(!link.overlay_snapshot().audio_devices_loading);

    // 2) 停止済みリンクでの未完了ガード Drop は起床通知を発火せず in_flight のみ解除すること。
    let link2 = Arc::new(crate::window::WindowPlaybackLink::new());
    let in_flight2 = Arc::new(AtomicBool::new(true));
    link2.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_loading = true;
    });
    let state_wakes = Arc::new(AtomicUsize::new(0));
    let state_wakes_cb = Arc::clone(&state_wakes);
    link2.set_state_wake_notify(Some(Arc::new(move || {
        state_wakes_cb.fetch_add(1, Ordering::AcqRel);
    })));
    link2.request_shutdown();
    let guard2 = super::AudioEnumGuard {
        in_flight: Arc::clone(&in_flight2),
        window_link: Arc::clone(&link2),
        completed: false,
    };
    drop(guard2);
    assert!(!in_flight2.load(Ordering::Acquire));
    assert_eq!(state_wakes.load(Ordering::Acquire), 0);
}

/// P3-SES-01: `set-overlay-meta` 適用時の `quality_options_rev` 不変/増加条件、
/// M5（`wake_notify` 非発火）、`SelectQuality` の rev 照合、および
/// `RequestCycleLoop` / `RequestCopyLink` / `RequestAddBookmark`（`can_bookmark` 制御）の配送を検証する。
#[test]
fn p3_ses_01_overlay_meta_rev_and_player_action_broadcast() {
    use crate::model::{OverlayLang, OverlayLoopMode};
    use crate::protocol::CommandRequest;
    use crate::window::WindowInputEvent;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    let sink = Arc::new(crate::audio::NullAudioSink::new());
    let session = Arc::new(PlayerSession::new(
        sink,
        true,
        100.0,
        1.0,
        "auto".to_string(),
    ));
    let mut rx = session.subscribe();
    let link = session.window_link();

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    link.set_wake_notify(Some(Arc::new(move || {
        wake_cb.fetch_add(1, Ordering::AcqRel);
    })));
    let state_wakes = Arc::new(AtomicUsize::new(0));
    let state_cb = Arc::clone(&state_wakes);
    link.set_state_wake_notify(Some(Arc::new(move || {
        state_cb.fetch_add(1, Ordering::AcqRel);
    })));

    let run = |cmd: serde_json::Value| {
        session.handle_command(
            1,
            CommandRequest {
                command: cmd.as_array().unwrap().clone(),
                request_id: Some(1),
            },
        )
    };

    // 1) 初回 quality_options 適用で rev が 0 -> 1 に進む（通常 wake は 0 回）
    let opts_v1 = json!([
        { "format": "bv*[height<=1080]+ba", "label": "1080p", "selected": true },
        { "format": "bv*+ba/b", "label": "Best", "selected": false },
    ]);
    assert_eq!(
        run(json!([
            "set-overlay-meta",
            {
                "lang": "ja",
                "quality_options": opts_v1,
                "loop_mode": "none",
                "can_bookmark": false,
            }
        ]))
        .response
        .error,
        "success"
    );
    let snap1 = link.overlay_snapshot();
    assert_eq!(snap1.lang, OverlayLang::Ja);
    assert_eq!(snap1.quality_options_rev, 1);
    assert_eq!(snap1.loop_mode, OverlayLoopMode::None);
    assert!(!snap1.can_bookmark);
    assert_eq!(wake_count.load(Ordering::Acquire), 0);
    assert_eq!(state_wakes.load(Ordering::Acquire), 1);

    // 2) lang / loop_mode のみ更新、または同値 quality_options 再送では rev が進まない
    assert_eq!(
        run(json!([
            "set-overlay-meta",
            { "lang": "en", "loop_mode": "all", "quality_options": opts_v1 }
        ]))
        .response
        .error,
        "success"
    );
    let snap2 = link.overlay_snapshot();
    assert_eq!(snap2.lang, OverlayLang::En);
    assert_eq!(snap2.loop_mode, OverlayLoopMode::All);
    assert_eq!(snap2.quality_options_rev, 1);
    assert_eq!(wake_count.load(Ordering::Acquire), 0);

    // 3) 完全同値パッチは state_wake も増やさない（M5 維持）
    let state_before_noop = state_wakes.load(Ordering::Acquire);
    assert_eq!(
        run(json!([
            "set-overlay-meta",
            { "lang": "en", "loop_mode": "all", "quality_options": opts_v1 }
        ]))
        .response
        .error,
        "success"
    );
    assert_eq!(state_wakes.load(Ordering::Acquire), state_before_noop);

    // 4) quality_options 実変化時のみ rev が 1 -> 2 に進む
    let opts_v2 = json!([
        { "format": "bv*[height<=1080]+ba", "label": "1080p", "selected": false },
        { "format": "bv*+ba/b", "label": "Best", "selected": true },
    ]);
    assert_eq!(
        run(json!(["set-overlay-meta", { "quality_options": opts_v2, "can_bookmark": true }]))
            .response
            .error,
        "success"
    );
    assert_eq!(link.overlay_snapshot().quality_options_rev, 2);
    assert!(link.overlay_snapshot().can_bookmark);

    // 5) 不正な set-overlay-meta は invalid parameter を返し状態を変えない
    assert_eq!(
        run(json!(["set-overlay-meta", { "quality_options": "bad" }]))
            .response
            .error,
        "invalid parameter"
    );
    assert_eq!(link.overlay_snapshot().quality_options_rev, 2);

    // 6) SelectQuality: stale rev(1) は無視、一致 rev(2) は set-quality Broadcast
    link.push_input_event(WindowInputEvent::SelectQuality { rev: 1, index: 1 });
    link.push_input_event(WindowInputEvent::SelectQuality { rev: 2, index: 1 });
    link.push_input_event(WindowInputEvent::RequestCycleLoop);
    link.push_input_event(WindowInputEvent::RequestCopyLink);
    link.push_input_event(WindowInputEvent::RequestAddBookmark);
    session.process_window_input_events();

    let mut received = Vec::new();
    while let Ok(SessionEvent::Broadcast(v)) = rx.try_recv() {
        received.push(v);
    }
    assert_eq!(
        received,
        vec![
            json!({ "event": "player-action", "action": "set-quality", "format": "bv*+ba/b" }),
            json!({ "event": "player-action", "action": "cycle-loop" }),
            json!({ "event": "player-action", "action": "copy-link" }),
            json!({ "event": "player-action", "action": "add-bookmark" }),
        ]
    );

    // 7) can_bookmark == false のときは RequestAddBookmark を送出しない
    assert_eq!(
        run(json!(["set-overlay-meta", { "can_bookmark": false }]))
            .response
            .error,
        "success"
    );
    link.push_input_event(WindowInputEvent::RequestAddBookmark);
    session.process_window_input_events();
    assert!(rx.try_recv().is_err());

    // P4-SES-01: set-overlay-meta で sponsor_segments と can_chat_popout を更新でき、
    // RequestChatPopout は can_chat_popout == true のときのみ chat-popout を送出する。
    let rev_before_sponsor = link.overlay_snapshot_revision();
    assert_eq!(
        run(json!(["set-overlay-meta", {
            "sponsor_segments": [
                { "start": 5.0, "end": 18.0, "color_rgb": 0x00D400, "label": "スポンサー (スキップ)" }
            ],
            "can_chat_popout": false,
        }]))
        .response
        .error,
        "success"
    );
    assert!(link.overlay_snapshot_revision() > rev_before_sponsor);
    assert_eq!(link.overlay_snapshot().sponsor_segments.len(), 1);
    assert!(!link.overlay_snapshot().can_chat_popout);

    // can_chat_popout == false のときは送出しない
    link.push_input_event(WindowInputEvent::RequestChatPopout);
    session.process_window_input_events();
    assert!(rx.try_recv().is_err());

    // can_chat_popout == true へ切替後は chat-popout を送出する
    assert_eq!(
        run(json!(["set-overlay-meta", { "can_chat_popout": true }]))
            .response
            .error,
        "success"
    );
    link.push_input_event(WindowInputEvent::RequestChatPopout);
    session.process_window_input_events();
    assert_eq!(
        rx.try_recv().ok().and_then(|ev| match ev {
            SessionEvent::Broadcast(v) => Some(v),
            _ => None,
        }),
        Some(json!({ "event": "player-action", "action": "chat-popout" }))
    );

    // 不正な sponsor_segments は invalid parameter を返し既存スナップショットを変えない
    assert_eq!(
        run(json!(["set-overlay-meta", {
            "sponsor_segments": [{ "start": 10.0, "end": 5.0, "color_rgb": 0, "label": "bad" }]
        }]))
        .response
        .error,
        "invalid parameter"
    );
    assert_eq!(link.overlay_snapshot().sponsor_segments.len(), 1);

    // loadfile / load-manifest の内部停止リセット（画質切替含む）では sponsor_segments を消さない
    let _ = session.stop_current_playback_for_load_and_start("reload-quality", true);
    assert_eq!(link.overlay_snapshot().sponsor_segments.len(), 1);
}
