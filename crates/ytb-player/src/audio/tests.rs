fn fill_test_output<T>(data: &mut [T], playback: &Arc<PlaybackShared>) -> bool
where
    T: Sample + FromSample<f32>,
{
    fill_output(
        data,
        playback,
        playback.track.spec.channels,
        playback.track.spec.sample_rate,
    )
}
use super::*;

fn test_track(frames: usize) -> AudioTrack {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    AudioTrack {
        spec,
        samples: vec![0.5; frames * 2],
        duration: frames as f64 / 48_000.0,
        title: "test".to_string(),
    }
}

#[test]
fn fill_output_advances_clock_and_reports_eof() {
    let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let mut data = [0.0_f32; 8];
    assert!(fill_test_output(&mut data, &playback));
    assert_eq!(playback.clock.consumed_frames(), 4);
    assert!(data.iter().all(|sample| *sample == 0.5));
}

#[test]
fn audcb_01_clock_jump_applies_at_consumed_boundary_in_fast_and_speed_paths() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };

    // 1. 等速高速経路: 境界サンプル消費前（consumed_after == 8）は未適用、消費後（== 12）で適用
    let fast_buffer = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
    let fast_pending = fast_buffer.pending_clock_jump_ns_handle();
    fast_buffer
        .push_samples(&[0.25_f32; 8 * 2], || false)
        .unwrap();
    assert!(fast_buffer.push_clock_jump(8, 500_000_000));
    assert_eq!(fast_pending.load(Ordering::Acquire), 500_000_000);
    fast_buffer
        .push_samples(&[0.5_f32; 8 * 2], || false)
        .unwrap();
    let fast_track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 0.0,
        title: "fast".to_string(),
    };
    let fast_playback = PlaybackShared::new_streaming(
        fast_track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&fast_buffer),
    );
    fast_playback.mark_ready();
    let mut first = [0.0_f32; 8 * 2];
    fill_test_output(&mut first, &fast_playback);
    assert_eq!(fast_playback.clock.consumed_frames(), 8);
    assert_eq!(fast_playback.clock.discontinuity_offset_ns(), 0);
    let mut second = [0.0_f32; 4 * 2];
    fill_test_output(&mut second, &fast_playback);
    assert_eq!(fast_playback.clock.consumed_frames(), 12);
    assert_eq!(fast_playback.clock.discontinuity_offset_ns(), 500_000_000);
    assert_eq!(fast_pending.load(Ordering::Acquire), 0);

    // 2. 倍速経路: scratch 先読みが境界を越えていても実消費フレームが境界を越えるまで適用しない
    let speed_buffer = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
    let speed_pending = speed_buffer.pending_clock_jump_ns_handle();
    speed_buffer
        .push_samples(&[0.25_f32; 20 * 2], || false)
        .unwrap();
    assert!(speed_buffer.push_clock_jump(20, 300_000_000));
    assert_eq!(speed_pending.load(Ordering::Acquire), 300_000_000);
    speed_buffer
        .push_samples(&[0.5_f32; 44 * 2], || false)
        .unwrap();
    let speed_track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 0.0,
        title: "speed".to_string(),
    };
    let speed_playback = PlaybackShared::new_streaming(
        speed_track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&speed_buffer),
    );
    speed_playback.set_speed(2.0);
    speed_playback.mark_ready();
    let mut chunk_a = [0.0_f32; 8 * 2]; // 2.0x -> 16 input frames consumed
    fill_test_output(&mut chunk_a, &speed_playback);
    assert_eq!(speed_playback.clock.consumed_frames(), 16);
    assert_eq!(speed_playback.clock.discontinuity_offset_ns(), 0);
    let mut chunk_b = [0.0_f32; 4 * 2]; // 2.0x -> 8 more input frames (total 24 > 20)
    fill_test_output(&mut chunk_b, &speed_playback);
    assert_eq!(speed_playback.clock.consumed_frames(), 24);
    assert_eq!(speed_playback.clock.discontinuity_offset_ns(), 300_000_000);
    assert_eq!(speed_pending.load(Ordering::Acquire), 0);
}

#[test]
fn fill_output_does_not_advance_while_paused() {
    let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(true, 100.0), 0.0);
    playback.mark_ready();
    let mut data = [1.0_f32; 8];
    assert!(!fill_test_output(&mut data, &playback));
    assert_eq!(playback.clock.consumed_frames(), 0);
    assert!(data.iter().all(|sample| *sample == 0.0));
}

#[test]
fn fill_output_does_not_report_eof_while_paused() {
    let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    playback
        .clock
        .seek_to(4.0 / 48_000.0, playback.track.frame_count());
    playback.set_paused(true);
    let mut data = [1.0_f32; 8];
    assert!(!fill_test_output(&mut data, &playback));
    assert!(playback.is_eof());
}

#[test]
fn p6_aud_002_audio_device_help_uses_host_ui_line_shape() {
    let help = audio_device_help();
    assert!(help.lines().any(|line| line.trim().starts_with("'auto' (")));
}

#[test]
fn p6_aud_003_wasapi_device_name_uses_mpv_endpoint_shape() {
    assert_eq!(
        wasapi_mpv_device_name("{0.0.0.00000000}.{518d0545-7f74-4937-8b72-f451bd455d1a}"),
        "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
    );
    assert_eq!(
        wasapi_mpv_device_name("{518d0545-7f74-4937-8b72-f451bd455d1a}"),
        "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
    );
}
#[test]
fn p3_seek_001_output_does_not_consume_while_seek_is_in_progress() {
    let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    playback.begin_seek();
    let mut data = [1.0_f32; 8];
    assert!(!fill_test_output(&mut data, &playback));
    assert_eq!(playback.clock.consumed_frames(), 0);
    playback.finish_seek(0.0);
    assert!(fill_test_output(&mut data, &playback));
}
#[test]
fn p4_speed_001_memory_track_consumes_input_frames_at_speed_rate() {
    // 等速 2 倍では 4 出力フレームで入力 8 フレームを消費する。
    let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
    playback.set_speed(2.0);
    playback.mark_ready();
    let mut data = [0.0_f32; 8];
    assert!(
        !fill_test_output(&mut data, &playback),
        "32 フレーム中 8 フレーム消費では eof ではない"
    );
    assert_eq!(playback.clock.consumed_frames(), 8);
}

#[test]
fn p4_speed_002_half_speed_consumes_half_input_frames() {
    let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
    playback.set_speed(0.5);
    playback.mark_ready();
    let mut data = [0.0_f32; 8];
    fill_test_output(&mut data, &playback);
    assert_eq!(playback.clock.consumed_frames(), 2);
}

#[test]
fn p4_speed_003_fractional_position_carries_across_callbacks() {
    // 0.5 倍速で奇数フレームを消費すると端数が次コールへ持ち越される。
    let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
    playback.set_speed(0.5);
    playback.mark_ready();
    let mut first = [0.0_f32; 2];
    let mut second = [0.0_f32; 2];
    fill_test_output(&mut first, &playback);
    fill_test_output(&mut second, &playback);
    assert_eq!(playback.clock.consumed_frames(), 1);
}

#[test]
fn p4_speed_005_streaming_roundtrip_to_normal_speed_does_not_drop_frames() {
    // 倍速から等速へ戻したとき、scratch に取り出し済みのフレームが
    // 残っていても欠落させず EOF まで消費できること。
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let buffer = std::sync::Arc::new(StreamingPcmBuffer::new(spec, 12.0));
    let total_frames = 96_usize;
    let samples = vec![0.5_f32; total_frames * 2];
    buffer.push_samples(&samples, || false).unwrap();
    buffer.set_eof();
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: total_frames as f64 / 48_000.0,
        title: "test".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        std::sync::Arc::clone(&buffer),
    );
    playback.set_speed(2.0);
    playback.mark_ready();
    let mut data = [0.0_f32; 8];
    fill_test_output(&mut data, &playback);
    let consumed_at_speed = playback.clock.consumed_frames();
    assert!(consumed_at_speed > 0, "倍速で消費が進んでいない");
    // 等速へ戻して残りをすべて消費する。
    playback.set_speed(1.0);
    let mut eof = false;
    for _ in 0..64 {
        let mut chunk = [0.0_f32; 16];
        if fill_test_output(&mut chunk, &playback) {
            eof = true;
            break;
        }
    }
    assert!(
        eof,
        "等速へ戻したあと EOF へ到達しない（scratch のフレームが欠落した可能性）"
    );
    assert_eq!(
        playback.clock.consumed_frames(),
        total_frames as u64,
        "入力フレームをすべて消費していない"
    );
}

#[test]
fn p6_aud_004_output_rate_conversion_keeps_input_clock_ratio() {
    // 48 kHz 入力を 44.1 kHz 出力へ出すとき、441 出力フレームで
    // 480 入力フレームを消費する。再生速度とは独立したデバイスレート差の変換。
    let playback = PlaybackShared::new(test_track(1_000), PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let mut data = vec![0.0_f32; 441];
    assert!(!fill_output(&mut data, &playback, 1, 44_100));
    assert_eq!(playback.clock.consumed_frames(), 480);
}

#[test]
fn p6_aud_009_backend_device_name_is_stable_and_single_line() {
    assert_eq!(
        backend_device_name("alsa", "hw:CARD=PCH,DEV=0"),
        "alsa/hw:CARD=PCH,DEV=0"
    );
    assert_eq!(
        backend_device_name("alsa", "line-one\nline-two's"),
        "alsa/line-one line-two_s"
    );
}

#[test]
fn p6_aud_005_stereo_to_mono_downmixes_channels() {
    let mut track = test_track(4);
    track.samples = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let mut data = [0.0_f32; 1];
    fill_output(&mut data, &playback, 1, 48_000);
    assert_eq!(data[0], 0.5);
}

#[test]
fn p6_aud_006_mono_to_stereo_duplicates_channel() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 1,
    };
    let track = AudioTrack {
        spec,
        samples: vec![0.25, 0.5],
        duration: 2.0 / 48_000.0,
        title: "test".to_string(),
    };
    let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let mut data = [0.0_f32; 4];
    fill_output(&mut data, &playback, 2, 48_000);
    assert_eq!(&data[..2], &[0.25, 0.25]);
    assert_eq!(&data[2..4], &[0.5, 0.5]);
}

#[test]
fn p9e_aud_001_stereo_to_surround_outputs_exact_silence_after_front_pair() {
    let samples = [0.25_f32, -0.5];
    for output_channels in [6_usize, 8] {
        for output_channel in 0..output_channels {
            let sample = mapped_input_sample(2, output_channels, output_channel, |input_channel| {
                samples[input_channel]
            });
            let expected = match output_channel {
                0 => 0.25,
                1 => -0.5,
                _ => 0.0,
            };
            assert_eq!(
                sample, expected,
                "output_channels={output_channels}, output_channel={output_channel}"
            );
        }
    }
}

#[test]
fn p9e_aud_002_mono_to_surround_never_repeats_into_lfe_or_rears() {
    let samples = [0.75_f32];
    for output_channels in [4_usize, 6, 8] {
        assert_eq!(
            mapped_input_sample(1, output_channels, 0, |input_channel| {
                samples[input_channel]
            }),
            0.75
        );
        assert_eq!(
            mapped_input_sample(1, output_channels, 1, |input_channel| {
                samples[input_channel]
            }),
            0.75
        );
        for output_channel in 2..output_channels {
            assert_eq!(
                mapped_input_sample(1, output_channels, output_channel, |input_channel| {
                    samples[input_channel]
                }),
                0.0,
                "LFE index 3 を含む後続チャンネルは厳密に無音であること"
            );
        }
    }
}

#[test]
fn persistent_cpal_binding_swap_outputs_silence_on_detach_and_guards_stale_detach() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let track1 = AudioTrack {
        spec,
        samples: vec![0.5; 480],
        duration: 0.005,
        title: "t1".to_string(),
    };
    let track2 = AudioTrack {
        spec,
        samples: vec![-0.25; 480],
        duration: 0.005,
        title: "t2".to_string(),
    };
    let pb1 = PlaybackShared::new(track1, PlaybackControl::new(false, 100.0), 0.0);
    pb1.mark_ready();
    let pb2 = PlaybackShared::new(track2, PlaybackControl::new(false, 100.0), 0.0);
    pb2.mark_ready();

    let slot = PersistentCpalSlot {
        device_name: "auto".to_string(),
        spec,
        binding: Arc::new(Mutex::new(None)),
        stop_stream: Arc::new(AtomicBool::new(false)),
        stream_failed: Arc::new(AtomicBool::new(false)),
        silent_callbacks: Arc::new(AtomicU32::new(0)),
        pending_eof: Arc::new(PendingEofSlot::new()),
        wake: Arc::new((Mutex::new(false), Condvar::new())),
        join: None,
    };

    assert!(slot.is_reusable_for("auto", spec));
    assert!(!slot.is_reusable_for("wasapi/other", spec));
    assert!(!slot.is_reusable_for(
        "auto",
        AudioSpec {
            sample_rate: 44_100,
            channels: 2,
        }
    ));

    let mut h1 = slot.bind(1, Arc::clone(&pb1), Box::new(|_| {}));
    let mut buf = [0.0_f32; 8];
    fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
    assert!(buf.iter().all(|&s| (s - 0.5).abs() < 1e-6));

    // 遷移デタッチ後は無音出力になり、スロット自体は再利用可能なまま残る
    h1.detach_for_transition();
    assert!(slot.is_idle());
    fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
    assert!(buf.iter().all(|&s| s == 0.0));

    // 次動画を再バインドし、古いハンドル h1 を再デタッチしても新バインディングを消さない
    let mut h2 = slot.bind(2, Arc::clone(&pb2), Box::new(|_| {}));
    h1.stop_and_join();
    assert!(!slot.is_idle());
    fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
    assert!(buf.iter().all(|&s| (s + 0.25).abs() < 1e-6));

    h2.stop_and_join();
    assert!(slot.is_idle());

    // stream_failed 時は再利用不可になる
    slot.stream_failed.store(true, Ordering::Release);
    assert!(!slot.is_reusable_for("auto", spec));
}

#[test]
fn persistent_cpal_slot_survives_20_rapid_switches_with_delayed_stale_drops() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let slot = PersistentCpalSlot {
        device_name: "auto".to_string(),
        spec,
        binding: Arc::new(Mutex::new(None)),
        stop_stream: Arc::new(AtomicBool::new(false)),
        stream_failed: Arc::new(AtomicBool::new(false)),
        silent_callbacks: Arc::new(AtomicU32::new(0)),
        pending_eof: Arc::new(PendingEofSlot::new()),
        wake: Arc::new((Mutex::new(false), Condvar::new())),
        join: None,
    };
    let mut stale_handles = Vec::new();
    let mut buf = [0.0_f32; 8];
    for i in 1..=20_u64 {
        let amp = (i as f32) * 0.02;
        let track = AudioTrack {
            spec,
            samples: vec![amp; 480],
            duration: 0.005,
            title: format!("clip-{i}"),
        };
        let pb = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        pb.mark_ready();
        let mut h = slot.bind(i, pb, Box::new(|_| {}));
        fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
        assert!(buf.iter().all(|&s| (s - amp).abs() < 1e-5));
        if i < 20 {
            h.detach_for_transition();
            assert!(slot.is_idle());
            stale_handles.push(h);
        } else {
            // 旧ハンドルを一斉に破棄しても最新バインディング(20)を破壊しないこと
            stale_handles.clear();
            assert!(!slot.is_idle());
            fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
            assert!(buf.iter().all(|&s| (s - amp).abs() < 1e-5));
            h.stop_and_join();
        }
    }
    assert!(slot.is_idle());
}

#[test]
fn mute_zeroes_output_without_losing_volume_in_fast_and_resampled_paths() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let track = AudioTrack {
        spec,
        samples: vec![0.5_f32; 480],
        duration: 0.005,
        title: "mute-test".to_string(),
    };
    let playback = PlaybackShared::new(track, PlaybackControl::new(false, 80.0), 0.0);
    playback.mark_ready();

    // 1) fast path (1.0x, 同一フォーマット): mute=true で無音かつ AudioClock が前進
    playback.set_muted(true);
    let mut buf = [1.0_f32; 8];
    fill_output(&mut buf, &playback, 2, 48_000);
    assert!(buf.iter().all(|&s| s == 0.0));
    assert_eq!(playback.clock.consumed_frames(), 4);
    assert_eq!(playback.control().volume, 80.0);
    assert!(playback.control().muted);

    // 2) リサンプル経路 (1.5x): mute=true で無音かつ AudioClock が前進
    playback.set_speed(1.5);
    let mut resampled_buf = [1.0_f32; 8];
    fill_output(&mut resampled_buf, &playback, 2, 48_000);
    assert!(resampled_buf.iter().all(|&s| s == 0.0));
    assert!(playback.clock.consumed_frames() > 4);

    // 3) ミュート解除で元の volume=80.0 (0.5 * 0.8 = 0.4) に復帰
    playback.set_muted(false);
    playback.set_speed(1.0);
    let mut unmuted_buf = [0.0_f32; 8];
    fill_output(&mut unmuted_buf, &playback, 2, 48_000);
    assert!(unmuted_buf.iter().all(|&s| (s - 0.4).abs() < 1e-5));
}

#[test]
fn player_opt_02_pause_fade_out_applies_linear_ramp_on_first_callback_then_silence() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let track = AudioTrack {
        spec,
        samples: vec![0.8_f32; 4800],
        duration: 0.05,
        title: "fade-test".to_string(),
    };
    let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let binding = Mutex::new(Some(ActiveAudioBinding {
        binding_id: 1,
        playback: Arc::clone(&playback),
        output_epoch: 0,
        on_eof: Arc::new(Mutex::new(Box::new(|_| {}))),
    }));
    let mut fade_state = CallbackFadeState::new(2);
    let silent_callbacks = AtomicU32::new(0);
    let pending_eof = PendingEofSlot::new();
    let wake = (Mutex::new(false), Condvar::new());

    // 1) 通常再生コールバックで末尾サンプルを記録する
    let mut buf = vec![0.0_f32; 480 * 2]; // 10ms @ 48kHz stereo
    fill_from_active_binding_with_state(
        &mut buf,
        &binding,
        2,
        48_000,
        &mut fade_state,
        &silent_callbacks,
        &pending_eof,
        &wake,
    );
    assert!(fade_state.had_audible_output);
    assert_eq!(silent_callbacks.load(Ordering::Acquire), 0);

    // 2) ポーズ遷移先頭 1 コールバックは 3ms (144 フレーム) の線形フェードアウト、以降は 0.0
    playback.set_paused(true);
    buf.fill(1.0_f32);
    fill_from_active_binding_with_state(
        &mut buf,
        &binding,
        2,
        48_000,
        &mut fade_state,
        &silent_callbacks,
        &pending_eof,
        &wake,
    );
    let fade_frames = (48_000 * CPAL_PAUSE_FADEOUT_MS) / 1000;
    assert_eq!(fade_frames, 144);
    assert!(buf[0] < 0.8 && buf[0] > 0.7);
    assert!(buf[(fade_frames - 1) * 2] > 0.0 && buf[(fade_frames - 1) * 2] < 0.02);
    for frame in 1..fade_frames {
        assert!(
            buf[frame * 2] < buf[(frame - 1) * 2],
            "フェードアウトが単調減少であること (frame={frame})"
        );
    }
    assert!(
        buf[fade_frames * 2..].iter().all(|&s| s == 0.0),
        "フェードアウト完了後の末尾は完全無音であること"
    );
    assert!(!fade_state.had_audible_output);
    assert_eq!(
        silent_callbacks.load(Ordering::Acquire),
        0,
        "フェードアウト出力コールバックは完全無音回数に数えない"
    );

    // 3) 2 回目以降のポーズ中コールバックは完全無音で silent_callbacks を加算する
    buf.fill(1.0_f32);
    fill_from_active_binding_with_state(
        &mut buf,
        &binding,
        2,
        48_000,
        &mut fade_state,
        &silent_callbacks,
        &pending_eof,
        &wake,
    );
    assert!(buf.iter().all(|&s| s == 0.0));
    assert_eq!(silent_callbacks.load(Ordering::Acquire), 1);
}

#[test]
fn player_opt_02_control_loop_drain_grace_lockfree_pause_play_and_failure_recovery() {
    struct MockControl {
        wake: Arc<(Mutex<bool>, Condvar)>,
        pause_count: Arc<AtomicU32>,
        play_count: Arc<AtomicU32>,
        rebuild_count: Arc<AtomicU32>,
        fail_next_play: Arc<AtomicBool>,
    }
    impl CpalStreamControl for MockControl {
        fn pause_stream(&mut self) -> Result<(), String> {
            // wake ロックが解放済みであることを try_lock で機械検証する（相互デッドロック防止）
            let _guard = self
                .wake
                .0
                .try_lock()
                .expect("stream.pause() は wake ロック解放後に呼ばれなければならない");
            self.pause_count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn play_stream(&mut self) -> Result<(), String> {
            let _guard = self
                .wake
                .0
                .try_lock()
                .expect("stream.play() は wake ロック解放後に呼ばれなければならない");
            self.play_count.fetch_add(1, Ordering::AcqRel);
            if self.fail_next_play.swap(false, Ordering::AcqRel) {
                Err("AUDCLNT_E_DEVICE_INVALIDATED".to_string())
            } else {
                Ok(())
            }
        }
        fn rebuild_after_play_failure(&mut self) -> Result<(), String> {
            let _guard = self
                .wake
                .0
                .try_lock()
                .expect("再構築も wake ロック外で呼ばれなければならない");
            self.rebuild_count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let playback = PlaybackShared::new(test_track(4800), PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    playback.set_state_notify(Some(make_wake_notifier(&wake)));

    let binding = Arc::new(Mutex::new(Some(ActiveAudioBinding {
        binding_id: 1,
        playback: Arc::clone(&playback),
        output_epoch: 0,
        on_eof: Arc::new(Mutex::new(Box::new(|_| {}))),
    })));
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stream_failed = Arc::new(AtomicBool::new(false));
    let callback_failed = Arc::new(AtomicBool::new(false));
    let silent_callbacks = Arc::new(AtomicU32::new(0));
    let pending_eof = Arc::new(PendingEofSlot::new());
    let pause_count = Arc::new(AtomicU32::new(0));
    let play_count = Arc::new(AtomicU32::new(0));
    let rebuild_count = Arc::new(AtomicU32::new(0));
    let fail_next_play = Arc::new(AtomicBool::new(true));

    let mut mock = MockControl {
        wake: Arc::clone(&wake),
        pause_count: Arc::clone(&pause_count),
        play_count: Arc::clone(&play_count),
        rebuild_count: Arc::clone(&rebuild_count),
        fail_next_play: Arc::clone(&fail_next_play),
    };

    let loop_binding = Arc::clone(&binding);
    let loop_stop = Arc::clone(&stop_stream);
    let loop_failed = Arc::clone(&stream_failed);
    let loop_cb_failed = Arc::clone(&callback_failed);
    let loop_silent = Arc::clone(&silent_callbacks);
    let loop_pending_eof = Arc::clone(&pending_eof);
    let loop_wake = Arc::clone(&wake);
    let worker = thread::spawn(move || {
        run_cpal_control_loop(
            &mut mock,
            &loop_binding,
            &loop_stop,
            &loop_failed,
            &loop_cb_failed,
            &loop_silent,
            &loop_pending_eof,
            &loop_wake,
            Duration::from_millis(60),
            Duration::from_millis(90),
            4,
        );
    });

    // 1) 猶予未満（25ms）の短時間デタッチ→再バインドでは stream.pause() が呼ばれない（連続切替保護）
    let saved = binding.lock().unwrap().take();
    notify_cpal_wake(&wake);
    thread::sleep(Duration::from_millis(25));
    *binding.lock().unwrap() = saved;
    notify_cpal_wake(&wake);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(
        pause_count.load(Ordering::Acquire),
        0,
        "ドレイン猶予未満の連続切替では stream.pause() を呼んではならない"
    );

    // 2) pause=true 後に 4 コールバック無音 + 猶予超過で stream.pause() が 1 回呼ばれる
    playback.set_paused(true);
    silent_callbacks.store(4, Ordering::Release);
    notify_cpal_wake(&wake);
    let deadline = Instant::now() + Duration::from_secs(2);
    while pause_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(pause_count.load(Ordering::Acquire), 1);

    // 3) 再開時に stream.play() が Err を返すと stream_failed=true と再構築が発火する
    playback.set_paused(false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while rebuild_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(play_count.load(Ordering::Acquire), 1);
    assert!(stream_failed.load(Ordering::Acquire));
    assert_eq!(rebuild_count.load(Ordering::Acquire), 1);

    stop_stream.store(true, Ordering::Release);
    notify_cpal_wake(&wake);
    worker.join().unwrap();
}

#[test]
fn player_opt_03_deferred_audio_sink_supports_auto_and_nonblocking_release_idle() {
    let ready: Arc<OnceLock<Arc<dyn AudioSink>>> = Arc::new(OnceLock::new());
    let waiter = Arc::new((Mutex::new(false), Condvar::new()));
    let sink = DeferredAudioSink {
        ready: Arc::clone(&ready),
        waiter: Arc::clone(&waiter),
    };
    // 初期化完了前でも auto 判定と release_idle_stream はブロックせずに戻る
    assert!(sink.supports_output_device("auto"));
    sink.release_idle_stream();

    let _ = ready.set(Arc::new(NullAudioSink::new()));
    {
        let mut done = waiter.0.lock().unwrap();
        *done = true;
    }
    waiter.1.notify_all();
    assert_eq!(sink.spec().sample_rate, 48_000);
    assert_eq!(sink.spec().channels, 2);
}

#[test]
fn player_opt_07_rt_callback_try_lock_outputs_silence_on_contention() {
    let playback = PlaybackShared::new(test_track(480), PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();
    let binding = Mutex::new(Some(ActiveAudioBinding {
        binding_id: 1,
        playback: Arc::clone(&playback),
        output_epoch: 0,
        on_eof: Arc::new(Mutex::new(Box::new(|_| {}))),
    }));
    let mut fade_state = CallbackFadeState::new(2);
    let silent_callbacks = AtomicU32::new(0);
    let pending_eof = PendingEofSlot::new();
    let wake = (Mutex::new(false), Condvar::new());

    // 同一スレッドで binding ロックを保持した状態で呼んでもデッドロックせず無音出力になること。
    let _held = binding.lock().unwrap();
    let mut buf = [0.75_f32; 16];
    fill_from_active_binding_with_state(
        &mut buf,
        &binding,
        2,
        48_000,
        &mut fade_state,
        &silent_callbacks,
        &pending_eof,
        &wake,
    );
    assert!(buf.iter().all(|&s| s == 0.0));
    assert_eq!(playback.clock.consumed_frames(), 0);
    assert_eq!(silent_callbacks.load(Ordering::Acquire), 0);
}

#[test]
fn player_opt_07_eof_offloaded_from_rt_callback_to_control_loop() {
    struct NoopControl;
    impl CpalStreamControl for NoopControl {
        fn pause_stream(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn play_stream(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn rebuild_after_play_failure(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let track = AudioTrack {
        spec,
        samples: vec![0.5_f32; 8], // 4 フレームで EOF
        duration: 4.0 / 48_000.0,
        title: "eof-offload".to_string(),
    };
    let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
    playback.mark_ready();

    let eof_events: Arc<Mutex<Vec<(u64, thread::ThreadId)>>> = Arc::new(Mutex::new(Vec::new()));
    let eof_events_cb = Arc::clone(&eof_events);
    let binding = Arc::new(Mutex::new(Some(ActiveAudioBinding {
        binding_id: 7,
        playback: Arc::clone(&playback),
        output_epoch: 0,
        on_eof: Arc::new(Mutex::new(Box::new(move |epoch| {
            eof_events_cb
                .lock()
                .unwrap()
                .push((epoch, thread::current().id()));
        }))),
    })));
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stream_failed = Arc::new(AtomicBool::new(false));
    let callback_failed = Arc::new(AtomicBool::new(false));
    let silent_callbacks = Arc::new(AtomicU32::new(0));
    let pending_eof = Arc::new(PendingEofSlot::new());
    let wake = Arc::new((Mutex::new(false), Condvar::new()));

    let rt_thread_id = thread::current().id();
    let mut fade_state = CallbackFadeState::new(2);
    let mut buf = [1.0_f32; 16]; // 8 フレーム > 4 フレームなので 1 回で EOF 到達
    fill_from_active_binding_with_state(
        &mut buf,
        &binding,
        2,
        48_000,
        &mut fade_state,
        &silent_callbacks,
        &pending_eof,
        &wake,
    );
    // 4 フレーム再生分は 0.5、後半 4 フレームは無音テールで埋まること。
    assert!(buf[..8].iter().all(|&s| (s - 0.5).abs() < 1e-6));
    assert!(buf[8..].iter().all(|&s| s == 0.0));
    // RT スレッド上では on_eof が直接呼ばれていないこと。
    assert!(
        eof_events.lock().unwrap().is_empty(),
        "RT コールバック内で on_eof を同期実行してはならない"
    );
    assert!(pending_eof.is_pending());

    // run_cpal_control_loop を別スレッドで起動し、オフロードされた EOF が 1 回だけ発火することを確認する。
    let loop_binding = Arc::clone(&binding);
    let loop_stop = Arc::clone(&stop_stream);
    let loop_failed = Arc::clone(&stream_failed);
    let loop_cb_failed = Arc::clone(&callback_failed);
    let loop_silent = Arc::clone(&silent_callbacks);
    let loop_pending = Arc::clone(&pending_eof);
    let loop_wake = Arc::clone(&wake);
    let worker = thread::spawn(move || {
        let mut ctrl = NoopControl;
        run_cpal_control_loop(
            &mut ctrl,
            &loop_binding,
            &loop_stop,
            &loop_failed,
            &loop_cb_failed,
            &loop_silent,
            &loop_pending,
            &loop_wake,
            Duration::from_millis(80),
            Duration::from_millis(100),
            4,
        );
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while eof_events.lock().unwrap().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    stop_stream.store(true, Ordering::Release);
    notify_cpal_wake(&wake);
    worker.join().unwrap();

    let events = eof_events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 0);
    assert_ne!(
        events[0].1, rt_thread_id,
        "on_eof は RT コールバックではなく制御スレッドで実行されること"
    );
}

#[test]
fn player_opt_07_speed_resample_prealloc_and_scratch_non_empty_sync() {
    let state = SpeedResampleState::new(2);
    assert!(state.scratch.capacity() >= SPEED_SCRATCH_PREALLOC_FRAMES * 2);
    let zero_ch = SpeedResampleState::new(0);
    assert!(zero_ch.scratch.capacity() >= SPEED_SCRATCH_PREALLOC_FRAMES);

    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let buffer = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
    let samples = vec![0.25_f32; 64 * 2];
    buffer.push_samples(&samples, || false).unwrap();
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 64.0 / 48_000.0,
        title: "scratch-sync".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    playback.set_speed(1.5);
    playback.mark_ready();
    assert!(!playback.scratch_non_empty.load(Ordering::Acquire));

    let mut chunk = [0.0_f32; 8];
    fill_output(&mut chunk, &playback, 2, 48_000);
    assert!(
        playback.scratch_non_empty.load(Ordering::Acquire),
        "scratch に未消費フレームが残る間は scratch_non_empty=true であること"
    );

    playback.begin_seek();
    playback.finish_seek(0.0);
    assert!(
        !playback.scratch_non_empty.load(Ordering::Acquire),
        "finish_seek 後は scratch_non_empty=false へ同期リセットされること"
    );
}

/// AUDIO-POISON-01: 汚染された wake Mutex でも notify_cpal_wake が signaled 更新と起床を行うこと。
#[test]
fn notify_cpal_wake_recovers_and_wakes_on_poisoned_mutex() {
    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    let poison_target = Arc::clone(&wake);
    let handle = thread::spawn(move || {
        let _guard = poison_target.0.lock().unwrap_or_else(|e| e.into_inner());
        panic!("intentional wake poison");
    });
    assert!(handle.join().is_err());
    assert!(wake.0.is_poisoned());

    let waiter_wake = Arc::clone(&wake);
    let notifier = thread::spawn(move || {
        notify_cpal_wake(&waiter_wake);
    });

    let mut signaled = crate::sync::lock_or_recover(&wake.0);
    while !*signaled {
        let (next, result) =
            crate::sync::wait_timeout_or_recover(&wake.1, signaled, Duration::from_secs(2));
        signaled = next;
        assert!(
            !result.timed_out() || *signaled,
            "汚染済み wake に対して notify_cpal_wake が起床通知を失わないこと"
        );
    }
    drop(signaled);
    notifier.join().expect("notifier thread should finish");
}

/// AUDIO-POISON-02: DeferredWakeGuard が初期化スレッドのパニック時にも待機側を起床させ、
/// DeferredAudioSink::inner が NullAudioSink フォールバックへ到達できること。
#[test]
fn deferred_wake_guard_wakes_inner_after_init_thread_panic() {
    let ready: Arc<OnceLock<Arc<dyn AudioSink>>> = Arc::new(OnceLock::new());
    let waiter = Arc::new((Mutex::new(false), Condvar::new()));
    let bg_waiter = Arc::clone(&waiter);
    let handle = thread::spawn(move || {
        let _guard = DeferredWakeGuard(bg_waiter);
        panic!("intentional init failure");
    });
    assert!(handle.join().is_err());

    let sink = DeferredAudioSink { ready, waiter };
    let resolved = sink.inner();
    assert_eq!(resolved.spec(), NullAudioSink::new().spec());
    assert!(resolved.supports_output_device("auto"));
}

/// PLAYER-NEW-03: AtomicPlaybackControl の全 6 フィールド更新・f64 ビット保持・世代ラップと
/// 複数スレッド並行アクセスでデータ不整合が起きないことを検証する。
#[test]
fn aud_rt_01_atomic_playback_control_roundtrip_and_epoch_wrap() {
    let mut initial = PlaybackControl::new(true, 37.25);
    initial.muted = true;
    initial.speed = 1.75;
    initial.output_epoch = u64::MAX;
    let atomic = AtomicPlaybackControl::new(initial);
    assert_eq!(atomic.snapshot(), initial);
    assert_eq!(atomic.bump_output_epoch(), 0);
    assert_eq!(atomic.output_epoch(), 0);

    let playback = PlaybackShared::new(test_track(480), PlaybackControl::new(false, 100.0), 0.0);
    playback.set_paused(true);
    playback.set_volume(62.5);
    playback.set_muted(true);
    playback.set_speed(1.25);
    assert_eq!(playback.request_output_rebuild(), 1);
    playback.request_stop();
    let snap = playback.control();
    assert!(snap.paused);
    assert_eq!(snap.volume.to_bits(), 62.5_f64.to_bits());
    assert!(snap.muted);
    assert!(snap.stop);
    assert_eq!(snap.speed.to_bits(), 1.25_f64.to_bits());
    assert_eq!(snap.output_epoch, 1);
    assert_eq!(playback.output_epoch(), 1);

    let shared = Arc::new(AtomicPlaybackControl::new(PlaybackControl::new(
        false, 10.0,
    )));
    let reader_ctrl = Arc::clone(&shared);
    let reader_started = Arc::new(AtomicBool::new(false));
    let started_flag = Arc::clone(&reader_started);
    let stop_reader = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_reader);
    let reader = thread::spawn(move || {
        let mut reads = 0_usize;
        while reads == 0 || !stop_flag.load(Ordering::Acquire) {
            let c = reader_ctrl.snapshot();
            assert!(
                c.volume == 10.0 || c.volume == 55.5 || c.volume == 88.25,
                "unexpected volume: {}",
                c.volume
            );
            assert!(
                c.speed == 1.0 || c.speed == 0.75 || c.speed == 1.5,
                "unexpected speed: {}",
                c.speed
            );
            if reads == 0 {
                started_flag.store(true, Ordering::Release);
            }
            reads += 1;
        }
        reads
    });
    while !reader_started.load(Ordering::Acquire) {
        thread::yield_now();
    }
    for i in 0..2000_u64 {
        shared.set_paused(i % 2 == 0);
        shared.set_volume(if i % 2 == 0 { 55.5 } else { 88.25 });
        shared.set_muted(i % 3 == 0);
        shared.set_speed(if i % 2 == 0 { 0.75 } else { 1.5 });
        let _ = shared.bump_output_epoch();
    }
    stop_reader.store(true, Ordering::Release);
    let reads = reader.join().unwrap();
    assert!(reads >= 1);
    assert_eq!(shared.output_epoch(), 2000);
}

/// PLAYER-NEW-03: ContiguousScratch が pop_frames_into と連動し、
/// 容量を維持したままカーソル進行・先頭圧縮・全消費 O(1) リセットできることを検証する。
#[test]
fn aud_rt_02_contiguous_scratch_compacts_without_reallocation() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let buffer = StreamingPcmBuffer::new(spec, 1.0);
    let src: Vec<f32> = (0..20).map(|i| i as f32 * 0.1).collect();
    buffer.push_samples(&src, || false).unwrap();

    let mut scratch = ContiguousScratch::with_capacity(16);
    let initial_cap = scratch.capacity();
    assert!(initial_cap >= 16);
    assert_eq!(scratch.extend_from_stream(&buffer, 0, 2), 0);
    assert_eq!(scratch.extend_from_stream(&buffer, 6, 2), 6);
    assert_eq!(scratch.len(), 12);
    assert_eq!(scratch.as_slice(), &src[..12]);
    assert_eq!(scratch.read_pos(), 0);

    // 末尾空き容量が足りる間は前方シフトせず read_pos を進めるだけ。
    scratch.consume(8);
    assert_eq!(scratch.read_pos(), 8);
    assert_eq!(scratch.len(), 4);
    assert_eq!(scratch.as_slice(), &src[8..12]);

    // ちょうど末尾空き容量に収まる追加要求（4 サンプル）では圧縮せず末尾へ追記する。
    assert_eq!(scratch.extend_from_stream(&buffer, 2, 2), 2);
    assert_eq!(scratch.read_pos(), 8);
    assert_eq!(scratch.capacity(), initial_cap);
    assert_eq!(scratch.as_slice(), &src[8..16]);

    // 末尾空き容量が不足する追加要求（4 サンプル > 空き 0）で先頭圧縮し、容量は再確保せず維持する。
    assert_eq!(scratch.extend_from_stream(&buffer, 2, 2), 2);
    assert_eq!(scratch.read_pos(), 0);
    assert_eq!(scratch.capacity(), initial_cap);
    assert_eq!(scratch.as_slice(), &src[8..20]);

    // 全消費で O(1) リセット、容量維持。
    scratch.consume(scratch.len());
    assert!(scratch.is_empty());
    assert_eq!(scratch.read_pos(), 0);
    assert_eq!(scratch.capacity(), initial_cap);
}

/// PLAYER-NEW-03: 連続複数コールバックの streaming 倍速再生で scratch 再確保が起きず、
/// scratch_non_empty 同期と EOF 全フレーム消費を保つことを検証する。
#[test]
fn aud_rt_03_streaming_speed_steady_state_no_realloc_and_exact_drain() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let total_frames = SPEED_SCRATCH_PREALLOC_FRAMES * 3;
    let buffer = Arc::new(StreamingPcmBuffer::new(spec, 4.0));
    let mut samples = Vec::with_capacity(total_frames * 2);
    for frame in 0..total_frames {
        let v = frame as f32 / total_frames as f32;
        samples.push(v);
        samples.push(v);
    }
    buffer.push_samples(&samples, || false).unwrap();
    buffer.set_eof();
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: total_frames as f64 / 48_000.0,
        title: "contiguous-scratch".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    playback.set_speed(1.5);
    playback.mark_ready();
    let initial_cap = crate::sync::lock_or_recover(&playback.speed_state)
        .scratch
        .capacity();

    let mut saw_scratch_non_empty = false;
    let mut saw_eof = false;
    let mut prev = -1.0_f32;
    for _ in 0..256 {
        let mut chunk = [0.0_f32; 256];
        let eof = fill_output(&mut chunk, &playback, 2, 48_000);
        if playback.scratch_non_empty.load(Ordering::Acquire) {
            saw_scratch_non_empty = true;
        }
        for frame in chunk.as_chunks::<2>().0 {
            assert_eq!(frame[0], frame[1]);
            if !eof && frame[0] > 0.0 {
                assert!(frame[0] >= prev - 1e-6);
                prev = frame[0];
            }
        }
        if eof {
            saw_eof = true;
            break;
        }
    }
    assert!(saw_scratch_non_empty);
    assert!(saw_eof);
    assert!(!playback.scratch_non_empty.load(Ordering::Acquire));
    assert_eq!(playback.clock.consumed_frames(), total_frames as u64);
    assert_eq!(
        crate::sync::lock_or_recover(&playback.speed_state)
            .scratch
            .capacity(),
        initial_cap
    );
}

/// PLAYER-NEW-03: RT 経路の speed_state が競合時はブロックせず無音かつ誤 EOF なしで返り、
/// 汚染時は try_lock_or_recover で回収して再生を継続できることを検証する。
#[test]
fn aud_rt_04_speed_state_try_lock_handles_contention_and_poison() {
    // (1) メモリ経路での競合（終端直前相当でも誤 EOF にしない）。
    let mem_playback =
        PlaybackShared::new(test_track(480), PlaybackControl::new(false, 100.0), 0.0);
    mem_playback.set_speed(1.5);
    mem_playback.mark_ready();
    {
        let _held = mem_playback.speed_state.lock().unwrap();
        let mut buf = [0.75_f32; 16];
        let eof = fill_output(&mut buf, &mem_playback, 2, 48_000);
        assert!(!eof);
        assert!(buf.iter().all(|&s| s == 0.0));
        assert_eq!(mem_playback.clock.consumed_frames(), 0);
    }

    // (2) streaming 経路での競合（stream EOF かつバッファ空でも誤 EOF にしない）。
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let empty_stream = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
    empty_stream.set_eof();
    let stream_track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 1.0,
        title: "contention-stream".to_string(),
    };
    let stream_playback = PlaybackShared::new_streaming(
        stream_track,
        PlaybackControl::new(false, 100.0),
        0.0,
        empty_stream,
    );
    stream_playback.set_speed(1.5);
    stream_playback.mark_ready();
    {
        let _held = stream_playback.speed_state.lock().unwrap();
        let mut buf = [0.5_f32; 16];
        let eof = fill_output(&mut buf, &stream_playback, 2, 48_000);
        assert!(!eof);
        assert!(buf.iter().all(|&s| s == 0.0));
        assert_eq!(stream_playback.clock.consumed_frames(), 0);
    }

    // (3) 汚染された speed_state でも回収して出力とクロック進行を継続できる。
    let poison_target = Arc::clone(&mem_playback);
    let handle = thread::spawn(move || {
        let _guard = poison_target
            .speed_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        panic!("intentional speed_state poison");
    });
    assert!(handle.join().is_err());
    assert!(mem_playback.speed_state.is_poisoned());
    let mut recovered_buf = [0.0_f32; 16];
    let _ = fill_output(&mut recovered_buf, &mem_playback, 2, 48_000);
    assert!(mem_playback.clock.consumed_frames() > 0);
    assert!(recovered_buf.iter().any(|&s| s > 0.0));
}

#[test]
fn pr10_audio_render_clamps_volume_and_silences_nan() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 1,
    };
    let track = AudioTrack {
        spec,
        samples: vec![0.5_f32; 64],
        duration: 64.0 / 48_000.0,
        title: "pr10-volume".to_string(),
    };

    let high = PlaybackShared::new(track.clone(), PlaybackControl::new(false, 500.0), 0.0);
    high.mark_ready();
    let mut high_buf = [0.0_f32; 8];
    fill_output(&mut high_buf, &high, 1, 48_000);
    let expected_high = 0.5_f32 * (crate::model::MAX_VOLUME_PERCENT / 100.0) as f32;
    assert!(high_buf.iter().all(|&s| (s - expected_high).abs() < 1e-6));

    let neg = PlaybackShared::new(track.clone(), PlaybackControl::new(false, -10.0), 0.0);
    neg.mark_ready();
    let mut neg_buf = [1.0_f32; 8];
    fill_output(&mut neg_buf, &neg, 1, 48_000);
    assert!(neg_buf.iter().all(|&s| s == 0.0));

    let nan = PlaybackShared::new(track, PlaybackControl::new(false, f64::NAN), 0.0);
    nan.mark_ready();
    let mut nan_buf = [1.0_f32; 8];
    fill_output(&mut nan_buf, &nan, 1, 48_000);
    assert!(nan_buf.iter().all(|&s| s == 0.0));
}

#[test]
fn pm01_finish_seek_resets_speed_state_and_scratch_before_clearing_seeking_flag() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let buffer = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
    let samples = vec![0.5_f32; 64 * 2];
    buffer.push_samples(&samples, || false).unwrap();
    let track = AudioTrack {
        spec,
        samples: Vec::new(),
        duration: 2.0,
        title: "pm01".to_string(),
    };
    let playback = PlaybackShared::new_streaming(
        track,
        PlaybackControl::new(false, 100.0),
        0.0,
        Arc::clone(&buffer),
    );
    playback.set_speed(1.5);
    playback.mark_ready();
    let mut chunk = [0.0_f32; 8];
    fill_output(&mut chunk, &playback, 2, 48_000);
    assert!(playback.scratch_non_empty.load(Ordering::Acquire));

    playback.begin_seek();
    playback.eof_notified.store(true, Ordering::Release);

    // speed_state ロック保持中は eof_notified / seek_in_progress が先行解除されないことを検証する。
    let held = playback.speed_state.lock().expect("speed_state poisoned");
    let worker_playback = Arc::clone(&playback);
    let finish_thread = thread::spawn(move || {
        worker_playback.finish_seek(1.0);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while playback.clock.position_seconds(2.0) < 1.0 && std::time::Instant::now() < deadline {
        thread::yield_now();
    }
    assert!(playback.clock.position_seconds(2.0) >= 1.0);
    for _ in 0..256 {
        thread::yield_now();
        assert!(
            playback.is_seeking(),
            "speed_state リセット完了前に seek_in_progress が解除されないこと"
        );
        assert!(
            playback.eof_notified.load(Ordering::Acquire),
            "speed_state リセット完了前に eof_notified が解除されないこと"
        );
        assert!(playback.scratch_non_empty.load(Ordering::Acquire));
    }
    drop(held);
    finish_thread.join().expect("finish_seek thread");

    assert!(!playback.is_seeking());
    assert!(!playback.eof_notified.load(Ordering::Acquire));
    assert!(!playback.scratch_non_empty.load(Ordering::Acquire));
    assert!(playback
        .speed_state
        .lock()
        .expect("speed_state poisoned")
        .scratch
        .is_empty());
}
