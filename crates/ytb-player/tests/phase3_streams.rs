mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{generate_av_mkv, wait_until, RangeHttpServer};
use ytb_player::decode::StreamingAudioDecodeHandle;
use ytb_player::demux::open_media_input;
use ytb_player::ffmpeg::VideoPlaybackHandle;
use ytb_player::model::{AudioSpec, MediaInput};

fn wav_bytes() -> Vec<u8> {
    let sample_rate = 48_000_u32;
    let frames = 9_600_u32;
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
    for index in 0..frames {
        let sample = ((index % 128) as i16 - 64) * 100;
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[test]
fn p3_http_002_ffmpeg_receives_ytdl_headers_on_streaming_audio_input() {
    let server = RangeHttpServer::start("/audio.wav", wav_bytes(), Some("audio/wav"));
    let headers = BTreeMap::from([
        ("User-Agent".to_string(), "ytb-player-test".to_string()),
        ("X-YTB-Test".to_string(), "phase3".to_string()),
    ]);
    let input = MediaInput::remote(server.url.clone(), headers, BTreeMap::new());
    let handle = match StreamingAudioDecodeHandle::start(input, AudioSpec::null_default(), 0.0) {
        Ok(handle) => handle,
        Err(error) => panic!("open failed: {error}; requests={:?}", server.requests()),
    };
    let buffer = handle.buffer();
    wait_until(
        || buffer.produced_frames() > 100 || buffer.error().is_some(),
        "HTTP 音声入力から PCM が decode されません",
    );
    assert_eq!(buffer.error(), None);
    handle.stop();
    let requests = server.requests();
    assert!(!requests.is_empty());
    assert!(
        requests.iter().any(|request| request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("X-YTB-Test: phase3"))),
        "requests={requests:?}"
    );
    assert!(
        requests.iter().any(|request| request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("User-Agent: ytb-player-test"))),
        "requests={requests:?}"
    );
}

#[test]
fn p3_retry_003_ffmpeg_http_403_is_classified_for_reresolution() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let join = std::thread::spawn({
        let requests = Arc::clone(&requests);
        let stop = Arc::clone(&stop);
        move || {
            while !stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                // accept した socket が非ブロッキングのままだと read が即時失敗するため blocking へ戻す。
                stream.set_nonblocking(false).unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                while request.len() < 8192 {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(count) => {
                            request.extend_from_slice(&chunk[..count]);
                            if request.windows(4).any(|part| part == [13, 10, 13, 10]) {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                requests
                    .lock()
                    .expect("http request log poisoned")
                    .push(String::from_utf8_lossy(&request).to_string());
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });
    let input = MediaInput::remote(
        format!("http://127.0.0.1:{port}/expired/audio.wav"),
        BTreeMap::from([("X-YTB-Test".to_string(), "forbidden".to_string())]),
        BTreeMap::new(),
    );
    let error = match open_media_input(&input) {
        Ok(_) => panic!("403 入力は失敗すること"),
        Err(error) => error,
    };
    assert!(
        error.is_http_forbidden(),
        "403 として再解決判定できないエラーです: {error}; requests={:?}",
        requests.lock().expect("http request log poisoned")
    );
    drop(error);
    stop.store(true, Ordering::Release);
    let _ = join.join();
}

#[test]
fn p9f_demux_001_initial_video_playback_uses_single_http_connection() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("av.mkv");
    generate_av_mkv(&media);
    let server = RangeHttpServer::start(
        "/audio.wav",
        std::fs::read(&media).unwrap(),
        Some("audio/wav"),
    );
    let input = MediaInput::remote(server.url.clone(), BTreeMap::new(), BTreeMap::new());
    let handle =
        VideoPlaybackHandle::start_input(input, 0.0, ytb_player::model::HwDecodeMode::No).unwrap();
    let shared = handle.shared();
    wait_until(
        || shared.queue_len() > 0 || shared.error().is_some(),
        "HTTP 映像入力からフレームが decode されません",
    );
    assert_eq!(shared.error(), None);
    handle.stop();
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        1,
        "初回オープンでは HTTP 接続が 1 回だけであること: {requests:?}"
    );
}
