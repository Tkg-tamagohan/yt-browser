//! CLI 引数・IPC プロトコル・字幕トラック切替の結合テストスイート。

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{
    assert_child_exits, connect_ipc, endpoint, endpoint as ipc_endpoint, generate_av_mkv,
    generate_black_mp4, generate_sine, get_property, property_event, quit_player,
    read_raw_json_line, send_command, set_property, spawn_player, wait_event, wait_event_named,
    wait_file_loaded, wait_response, ChildGuard, RangeHttpServer, StaticHttpServer,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

// ---------------------------------------------------------------------------
// 音声再生と IPC 制御（旧 phase1_audio_ipc）
// ---------------------------------------------------------------------------

async fn run_ipc_scenario<S>(stream: S, audio_path: &Path)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["get_property","mpv-version"],"request_id":1}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 1).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"]
        .as_str()
        .unwrap()
        .starts_with("ytb-player "));

    send_command(
        &mut writer,
        json!({"command":["get_property","audio-device"],"request_id":14}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 14).await;
    assert_eq!(response["error"], "success");
    assert_eq!(response["data"], json!("auto"));
    send_command(
        &mut writer,
        json!({"command":["set_property","audio-device","auto"],"request_id":15}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 15).await;
    assert_eq!(response["error"], "success");

    for (request_id, observe_id, property) in [
        (2, 100, "pause"),
        (3, 101, "eof-reached"),
        (4, 102, "volume"),
        (5, 103, "duration"),
    ] {
        send_command(
            &mut writer,
            json!({"command":["observe_property",observe_id,property],"request_id":request_id}),
        )
        .await;
        let response = wait_response(&mut reader, &mut events, request_id).await;
        assert_eq!(response["error"], "success");
    }

    send_command(
        &mut writer,
        json!({"command":["loadfile",audio_path.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":6}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 6).await;
    assert_eq!(response["error"], "success");
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("file-loaded")
    })
    .await;

    send_command(
        &mut writer,
        json!({"command":["get_property","duration"],"request_id":7}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 7).await;
    assert_eq!(response["error"], "success");
    let duration = response["data"].as_f64().unwrap();
    assert!(duration > 0.15, "duration={duration}");

    send_command(
        &mut writer,
        json!({"command":["set_property","pause",true],"request_id":8}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 8).await;
    assert_eq!(response["error"], "success");
    wait_event(
        &mut reader,
        &mut events,
        property_event("pause", json!(true)),
    )
    .await;

    send_command(
        &mut writer,
        json!({"command":["get_property","time-pos"],"request_id":9}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 9).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"].as_f64().unwrap() >= 0.0);

    send_command(
        &mut writer,
        json!({"command":["set_property","volume",35.0],"request_id":10}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 10).await;
    assert_eq!(response["error"], "success");
    wait_event(
        &mut reader,
        &mut events,
        property_event("volume", json!(35.0)),
    )
    .await;

    send_command(
        &mut writer,
        json!({"command":["set_property","pause",false],"request_id":11}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 11).await;
    assert_eq!(response["error"], "success");

    wait_event(
        &mut reader,
        &mut events,
        property_event("eof-reached", json!(true)),
    )
    .await;
    wait_event(
        &mut reader,
        &mut events,
        property_event("pause", json!(true)),
    )
    .await;

    send_command(
        &mut writer,
        json!({"command":["get_property","pause"],"request_id":12}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 12).await;
    assert_eq!(response["error"], "success");
    assert_eq!(response["data"], json!(true));
    assert!(
        !events
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("end-file")),
        "--keep-open=yes の自然終端で end-file は送出されないこと: {events:?}"
    );

    // keep-open=yes で EOF 待機中から次ファイルをロードすると end-file("stop") が 1 回だけ来る
    send_command(
        &mut writer,
        json!({"command":["loadfile",audio_path.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":16}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 16).await;
    assert_eq!(response["error"], "success");
    let end_file = wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("end-file")
    })
    .await;
    assert_eq!(end_file["reason"], json!("stop"));
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("file-loaded")
    })
    .await;
    assert!(
        !events
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("end-file")),
        "次ファイルロード時に end-file が二重送出されないこと: {events:?}"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":13})).await;
    let response = wait_response(&mut reader, &mut events, 13).await;
    assert_eq!(response["error"], "success");
}

#[tokio::test]
async fn p1_ipc_001_audio_playback_and_keep_open_eof_are_mpv_compatible() {
    let temp = tempfile::tempdir().unwrap();
    let audio = temp.path().join("sine.wav");
    generate_sine(&audio);
    let endpoint = ipc_endpoint(temp.path(), "phase1-test");
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=yes")
            .arg("--volume=100")
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    run_ipc_scenario(stream, &audio).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("quit 後も ytb-player が終了しません");
}

#[tokio::test]
async fn p1_ipc_keep_open_no_emits_end_file_eof() {
    let temp = tempfile::tempdir().unwrap();
    let audio = temp.path().join("sine.wav");
    generate_sine(&audio);
    let endpoint = ipc_endpoint(temp.path(), "phase1-keep-open-no");
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=no")
            .arg("--volume=100")
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["observe_property",101,"eof-reached"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );

    send_command(
        &mut writer,
        json!({"command":["loadfile",audio.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":2}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 2).await["error"],
        "success"
    );
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("file-loaded")
    })
    .await;

    wait_event(
        &mut reader,
        &mut events,
        property_event("eof-reached", json!(true)),
    )
    .await;
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("end-file")
            && value.get("reason").and_then(Value::as_str) == Some("eof")
    })
    .await;

    // --keep-open=no で自然終端時はアンロード済みのため、次ファイル読み込みで
    // end-file("stop") が追加送出されないことを検証する
    send_command(
        &mut writer,
        json!({"command":["loadfile",audio.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":4}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 4).await["error"],
        "success"
    );
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("file-loaded")
    })
    .await;
    assert!(
        !events
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("end-file")),
        "--keep-open=no の EOF 後再ロードで end-file(\"stop\") が二重送出されないこと: {events:?}"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":3})).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 3).await["error"],
        "success"
    );
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("quit 後も ytb-player が終了しません");
}

#[tokio::test]
async fn p1_ipc_keep_open_no_concurrent_load_after_eof_preserves_event_order() {
    let temp = tempfile::tempdir().unwrap();
    let audio = temp.path().join("sine.wav");
    generate_sine(&audio);
    let endpoint = ipc_endpoint(temp.path(), "phase1-keep-open-no-concurrent");
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=no")
            .arg("--volume=100")
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["observe_property",101,"eof-reached"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );

    send_command(
        &mut writer,
        json!({"command":["loadfile",audio.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":2}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 2).await["error"],
        "success"
    );
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("file-loaded")
    })
    .await;

    // eof-reached=true 受信直後に end-file("eof") を待たず次ファイルを並行 loadfile する
    wait_event(
        &mut reader,
        &mut events,
        property_event("eof-reached", json!(true)),
    )
    .await;
    events.clear();

    send_command(
        &mut writer,
        json!({"command":["loadfile",audio.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":3}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 3).await["error"],
        "success"
    );

    // 2 本目の file-loaded まで全ライフサイクルイベントを順番通り収集する
    let mut lifecycle = Vec::new();
    for ev in events.drain(..) {
        if let Some(name) = ev.get("event").and_then(Value::as_str) {
            if matches!(name, "end-file" | "start-file" | "file-loaded") {
                lifecycle.push(ev);
            }
        }
    }
    let has_loaded = |list: &[Value]| {
        list.iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("file-loaded"))
    };
    while !has_loaded(&lifecycle) {
        let ev = wait_event(&mut reader, &mut events, |value| {
            matches!(
                value.get("event").and_then(Value::as_str),
                Some("end-file" | "start-file" | "file-loaded")
            )
        })
        .await;
        lifecycle.push(ev);
    }

    let names: Vec<&str> = lifecycle
        .iter()
        .filter_map(|v| v.get("event").and_then(Value::as_str))
        .collect();
    assert_eq!(
        names,
        vec!["end-file", "start-file", "file-loaded"],
        "並行 loadfile 時も end-file -> start-file -> file-loaded の順で 1 回ずつ送出されること: {lifecycle:?}"
    );
    let end_reason = lifecycle[0]["reason"].as_str().unwrap_or("");
    assert!(
        matches!(end_reason, "eof" | "stop"),
        "先行 end-file は eof または stop であること: {lifecycle:?}"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":4})).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 4).await["error"],
        "success"
    );
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("quit 後も ytb-player が終了しません");
}

#[tokio::test]
async fn p5_ipc_002_quit_without_waiting_for_response_still_shuts_down() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = ipc_endpoint(temp.path(), "phase1-test");
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    {
        let mut stream = connect_ipc(&endpoint).await;
        send_command(&mut stream, json!({"command":["quit"],"request_id":1})).await;
    }
    for _ in 0..200 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("応答を読まず切断した quit で ytb-player が終了しません");
}

#[test]
fn p1_arg_001_audio_device_help_uses_yt_browser_parser_shape() {
    let output = Command::new(env!("CARGO_BIN_EXE_ytb-player"))
        .arg("--audio-device=help")
        .output()
        .expect("ytb-player --audio-device=help を起動できること");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("'auto' (") && line.ends_with(')')
        }),
        "stdout={stdout}"
    );
}

// ---------------------------------------------------------------------------
// 字幕トラック切替と合成スクリーンショット（旧 phase5_subtitles）
// ---------------------------------------------------------------------------

fn fake_ytdlp(temp: &Path, manifest: &str) -> PathBuf {
    let manifest_path = temp.join("manifest.json");
    std::fs::write(&manifest_path, manifest).unwrap();
    let manifest_path = manifest_path.to_string_lossy().replace('\\', "/");
    let python = temp.join("fake_ytdlp.py");
    std::fs::write(
        &python,
        format!(
            "from pathlib import Path\nprint(Path(r\"{manifest_path}\").read_text(encoding=\"utf-8\"))\n"
        ),
    )
    .unwrap();
    let python = python.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = temp.join("fake-yt-dlp");
        std::fs::write(&wrapper, format!("#!/bin/sh\nexec python3 \"{python}\"\n")).unwrap();
        let mut permissions = wrapper.metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions).unwrap();
        wrapper
    }
    #[cfg(windows)]
    {
        let wrapper = temp.join("fake-yt-dlp.bat");
        std::fs::write(&wrapper, format!("@echo off\r\npython \"{python}\"\r\n")).unwrap();
        wrapper
    }
}

async fn screenshot_once<R, W>(
    reader: &mut R,
    writer: &mut W,
    events: &mut Vec<Value>,
    first_request_id: u64,
    path: &Path,
) where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut last_response = Value::Null;
    for attempt in 0..20 {
        let request_id = first_request_id + attempt;
        send_command(
            writer,
            json!({"command":["screenshot-to-file",path.to_string_lossy(),"subtitles"],"request_id":request_id}),
        )
        .await;
        let response = wait_response(reader, events, request_id).await;
        if response["error"] == "success" {
            assert!(
                path.is_file(),
                "screenshot がありません: {}",
                path.display()
            );
            return;
        }
        last_response = response;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("screenshot response: {last_response}");
}

fn bright_pixel_count(path: &Path) -> usize {
    let file = std::fs::File::open(path).unwrap();
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder.read_info().unwrap();
    let mut buffer = vec![0; reader.output_buffer_size().expect("PNG 出力サイズ")];
    let info = reader.next_frame(&mut buffer).unwrap();
    buffer[..info.buffer_size()]
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 30 && pixel[1] > 30 && pixel[2] > 30)
        .count()
}

async fn run_phase5_ipc_scenario<S>(stream: S, screenshot_dir: &Path)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["observe_property",11,"track-list"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );
    send_command(
        &mut writer,
        json!({"command":["observe_property",12,"sid"],"request_id":2}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 2).await["error"],
        "success"
    );

    send_command(
        &mut writer,
        json!({"command":["loadfile","https://www.youtube.com/watch?v=phase5"],"request_id":3}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 3).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;

    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        90,
        "pause",
        json!(true),
    )
    .await;

    let tracks = get_property(&mut reader, &mut writer, &mut events, 4, "track-list").await;
    let tracks = tracks.as_array().expect("track-list は配列");
    assert_eq!(tracks.len(), 3, "track-list={tracks:?}");
    assert_eq!(tracks[0]["id"], 1);
    assert_eq!(tracks[0]["type"], "sub");
    assert_eq!(tracks[0]["lang"], "ja");
    assert_eq!(tracks[1]["id"], 2);
    assert_eq!(tracks[1]["lang"], "en");
    assert_eq!(tracks[2]["id"], 3);
    assert_eq!(tracks[2]["lang"], "en");
    assert_eq!(tracks[0]["selected"], false);
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 5, "sid").await,
        "no"
    );

    send_command(
        &mut writer,
        json!({"command":["seek",0.2,"absolute"],"request_id":6}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 6).await["error"],
        "success"
    );

    send_command(
        &mut writer,
        json!({"command":["screenshot-to-file",screenshot_dir.join("bad.png").to_string_lossy(),123],"request_id":98}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 98).await["error"],
        "invalid parameter"
    );

    set_property(&mut reader, &mut writer, &mut events, 101, "sid", json!(2)).await;
    let en_png = screenshot_dir.join("en.png");
    screenshot_once(&mut reader, &mut writer, &mut events, 100, &en_png).await;

    set_property(&mut reader, &mut writer, &mut events, 7, "sid", json!(1)).await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 8, "sid").await,
        1
    );
    assert!(events.iter().any(|event| {
        event.get("name").and_then(Value::as_str) == Some("track-list")
            && event
                .get("data")
                .and_then(Value::as_array)
                .is_some_and(|tracks| {
                    tracks
                        .iter()
                        .any(|track| track["id"] == 1 && track["selected"] == true)
                })
    }));
    let ja_png = screenshot_dir.join("ja.png");
    screenshot_once(&mut reader, &mut writer, &mut events, 200, &ja_png).await;

    set_property(&mut reader, &mut writer, &mut events, 9, "sid", json!("no")).await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 10, "sid").await,
        "no"
    );
    let no_png = screenshot_dir.join("no.png");
    screenshot_once(&mut reader, &mut writer, &mut events, 300, &no_png).await;

    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        11,
        "sid",
        json!("auto"),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 12, "sid").await,
        "auto"
    );

    let en_count = bright_pixel_count(&en_png);
    let ja_count = bright_pixel_count(&ja_png);
    let no_count = bright_pixel_count(&no_png);
    assert!(en_count > 10, "EN グリフが写っていません: {en_count}");
    assert!(
        ja_count > en_count * 3,
        "字幕切替後のグリフ差が不足しています: en={en_count}, ja={ja_count}"
    );
    assert_eq!(no_count, 0, "sid=no で字幕が残っています");

    send_command(&mut writer, json!({"command":["quit"],"request_id":99})).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 99).await["error"],
        "success"
    );
}

#[tokio::test]
async fn p5_ipc_001_subtitle_track_switching_and_composited_screenshot() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("black.mp4");
    generate_black_mp4(&media);
    let media_bytes = std::fs::read(&media).unwrap();
    let vtt_en = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nE\n".to_vec();
    let vtt_ja = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nWWWWWWWW\n".to_vec();
    let server = StaticHttpServer::start(vec![
        ("/video.mp4".to_string(), media_bytes, "video/mp4"),
        ("/en.vtt".to_string(), vtt_en, "text/vtt"),
        ("/ja.vtt".to_string(), vtt_ja, "text/vtt"),
    ]);
    let manifest = json!({
        "title": "phase5",
        "duration": 1.2,
        "format_id": "v",
        "requested_formats": [{
            "url": server.url("/video.mp4"),
            "format_id": "v",
            "protocol": "http",
            "ext": "mp4",
            "vcodec": "avc1",
            "acodec": "none",
            "width": 96,
            "height": 64,
            "fps": 10.0
        }],
        "subtitles": {
            "en": [
                {"url": server.url("/en.vtt"), "ext": "vtt"},
                {"url": server.url("/en.vtt"), "ext": "srv3"}
            ],
            "ja": [{"url": server.url("/ja.vtt"), "ext": "vtt"}]
        },
        "automatic_captions": {
            "en": [{"url": server.url("/en.vtt"), "ext": "vtt"}]
        }
    })
    .to_string();
    let fake = fake_ytdlp(temp.path(), &manifest);
    let endpoint = ipc_endpoint(temp.path(), "phase5-test");
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=yes")
            .arg("--ytdl=yes")
            .arg(format!(
                "--script-opts=ytdl_hook-ytdl_path={}",
                fake.to_string_lossy()
            ))
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    run_phase5_ipc_scenario(stream, temp.path()).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn p5_ytdl_001_webvtt_is_preferred_and_srv3_is_not_exposed() {
    let server = StaticHttpServer::start(vec![(
        "/captions.vtt".to_string(),
        b"WEBVTT

00:00:00.000 --> 00:00:01.000
hello
"
        .to_vec(),
        "text/vtt",
    )]);
    let streams = [
        ytb_player::model::SubtitleStream {
            url: server.url("/captions.vtt"),
            language: "en".to_string(),
            extension: "vtt".to_string(),
            automatic: false,
            headers: Default::default(),
        },
        ytb_player::model::SubtitleStream {
            url: "https://example.invalid/a.srv3".to_string(),
            language: "en".to_string(),
            extension: "srv3".to_string(),
            automatic: false,
            headers: Default::default(),
        },
    ];
    let tracks = ytb_player::subtitle::subtitle_tracks_from_streams(&streams);
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].language, "en");
    assert!(tracks[0].lines_at(0.5).is_empty());
    assert!(tracks[0].ensure_loaded());
    assert_eq!(tracks[0].lines_at(0.5), vec!["hello"]);
}

// ---------------------------------------------------------------------------
// CLI 引数検証・セキュリティ・IPC 防御・マニフェスト接続（旧 phase9_cli_ipc）
// ---------------------------------------------------------------------------

#[test]
fn p9_cli_101_version_flag_exits_zero_at_any_position() {
    for flag in ["--version", "-V", "-v"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--input-ipc-server=unused")
            .arg(flag)
            .arg("--hwdec=invalid")
            .output()
            .expect("ytb-player --version を起動できること");
        assert_eq!(output.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.starts_with("ytb-player "), "stdout={stdout}");
    }
}

#[test]
fn p9_sec_cli_101_unknown_option_value_is_masked_on_stderr() {
    let output = Command::new(env!("CARGO_BIN_EXE_ytb-player"))
        .arg("--input-ipc-server=unused")
        .arg("--proxy-auth=user:super-secret")
        .arg("--hwdec=invalid")
        .output()
        .expect("ytb-player を起動できること");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("super-secret"), "stderr={stderr}");
    assert!(
        stderr.contains("--proxy-auth=<redacted>"),
        "stderr={stderr}"
    );
}

#[tokio::test]
async fn p9_cli_102_yt_browser_startup_combination_is_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "startup");
    let log_file = temp.path().join("ytb-player.log");
    let extra = [
        "--hwdec=auto-safe".to_string(),
        "--demuxer-max-bytes=48MiB".to_string(),
        "--demuxer-max-back-bytes=16MiB".to_string(),
        "--load-stats-overlay=no".to_string(),
        "--script-opts=ytdl_hook-ytdl_path=yt-dlp,wheel-volume_delta=5".to_string(),
        format!("--log-file={}", log_file.to_string_lossy()),
    ];
    let mut child = spawn_player(&endpoint, &extra);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    let missing_media = temp.path().join("missing.mp4");
    send_command(
        &mut writer,
        json!({"command":["loadfile",missing_media.to_string_lossy()],"request_id":10}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 10).await;
    assert_eq!(response["error"], "success");
    let mut saw_end_file = events.iter().any(|value| value["event"] == "end-file");
    for _ in 0..100 {
        if saw_end_file {
            break;
        }
        let value = read_raw_json_line(&mut reader, Duration::from_secs(5)).await;
        saw_end_file |= value["event"] == "end-file";
    }
    assert!(saw_end_file, "end-file event があること");
    send_command(&mut writer, json!({"command":["quit"],"request_id":11})).await;
    let response = wait_response(&mut reader, &mut events, 11).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
    let mut stderr_text = String::new();
    if let Some(mut stderr) = child.0.stderr.take() {
        use std::io::Read as _;
        stderr.read_to_string(&mut stderr_text).unwrap();
    }
    assert!(
        !stderr_text.contains("warning:"),
        "起動互換オプションの警告が stderr に出ています: {stderr_text}"
    );
    assert!(log_file.exists(), "log file が作成されること");
    let log_text = std::fs::read_to_string(&log_file).unwrap();
    assert!(log_text.contains("loadfile"), "log={log_text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            log_file.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

fn compile_mock_ytdlp(temp: &Path) -> PathBuf {
    let source = temp.join("mock_ytdlp.rs");
    std::fs::write(
        &source,
        r#"fn main() {
            eprintln!("ERROR: [youtube] abc123: Private video");
            std::process::exit(1);
        }
"#,
    )
    .unwrap();
    let executable = if cfg!(windows) {
        temp.join("mock-ytdlp.exe")
    } else {
        temp.join("mock-ytdlp")
    };
    let output = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string()))
        .arg(&source)
        .arg("-O")
        .arg("-o")
        .arg(&executable)
        .output()
        .expect("mock yt-dlp を rustc でビルドできること");
    assert!(
        output.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    executable
}

#[tokio::test]
async fn p9_ytdl_101_log_message_precedes_end_file_for_private_video() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "ytdl-log");
    let mock = compile_mock_ytdlp(temp.path());
    let extra = [
        "--ytdl=yes".to_string(),
        format!(
            "--script-opts=ytdl_hook-ytdl_path={}",
            mock.to_string_lossy()
        ),
    ];
    let mut child = spawn_player(&endpoint, &extra);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["request_log_messages","error"],"request_id":1}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 1).await;
    assert_eq!(response["error"], "success");

    send_command(
        &mut writer,
        json!({"command":["loadfile","https://www.youtube.com/watch?v=abc123"],"request_id":2}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 2).await;
    assert_eq!(response["error"], "success");

    let mut ordered_events = Vec::new();
    for _ in 0..20 {
        let value = if let Some(value) = events.first().cloned() {
            events.remove(0);
            value
        } else {
            read_raw_json_line(&mut reader, Duration::from_secs(5)).await
        };
        if value.get("event").is_some() {
            ordered_events.push(value.clone());
            if value.get("event").and_then(Value::as_str) == Some("end-file") {
                break;
            }
        }
    }
    assert!(ordered_events.len() >= 2, "events={ordered_events:?}");
    assert_eq!(ordered_events[0]["event"], "start-file");
    assert_eq!(ordered_events[1]["event"], "log-message");
    assert_eq!(ordered_events[1]["prefix"], "ytdl_hook");
    assert_eq!(ordered_events[1]["level"], "error");
    assert!(
        ordered_events[1]["text"]
            .as_str()
            .unwrap()
            .contains("Private video"),
        "text={}",
        ordered_events[0]["text"]
    );
    assert!(
        ordered_events
            .iter()
            .any(|value| value["event"] == "end-file" && value["reason"] == "error"),
        "events={ordered_events:?}"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":3})).await;
    let response = wait_response(&mut reader, &mut events, 3).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn p9_ipc_101_overlong_line_is_rejected_without_unbounded_allocation() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "line-limit");
    let mut child = spawn_player(&endpoint, &[]);
    let mut stream = connect_ipc(&endpoint).await;
    let mut payload = vec![b'a'; ytb_player::ipc::MAX_IPC_LINE_BYTES + 1];
    payload.push(b'\n');
    let _ = stream.write_all(&payload).await;
    let _ = stream.flush().await;
    let mut byte = [0_u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
        .await
        .expect("IPC 切断待ちがタイムアウト")
        .unwrap();
    assert_eq!(read, 0, "上限超過行は接続を閉じること");
    drop(stream);
    send_quit_on_new_client(&endpoint).await;
    assert_child_exits(&mut child);
}

async fn send_quit_on_new_client(endpoint: &Path) {
    let stream = connect_ipc(endpoint).await;
    quit_player(stream).await;
}

#[cfg(unix)]
#[tokio::test]
async fn p9_sec_ipc_101_unix_socket_is_owner_private() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "socket-mode");
    let mut child = spawn_player(&endpoint, &[]);
    for _ in 0..200 {
        if endpoint.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        endpoint.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let stream = connect_ipc(&endpoint).await;
    quit_player(stream).await;
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn p9f_manifest_001_same_url_manifest_uses_single_connection_and_persistent_seeks() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("av.mkv");
    generate_av_mkv(&media);
    let server = RangeHttpServer::start("/av.mkv", std::fs::read(&media).unwrap(), None);
    let endpoint = endpoint(temp.path(), "phase9f-manifest");
    let mut child = spawn_player(&endpoint, &[]);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    let manifest = json!({
        "video": {"url": server.url, "headers": {}},
        "audio": {"url": server.url, "headers": {}},
        "duration_seconds": 1.2
    });
    let manifest_json = serde_json::to_string(&manifest).unwrap();
    send_command(
        &mut writer,
        json!({"command":["load-manifest", manifest_json, "replace"],"request_id":100}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 100).await;
    assert_eq!(response["error"], "success");
    let file_loaded = wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(file_loaded["event"], "file-loaded");
    assert!(
        events.iter().any(|value| value["event"] == "start-file"),
        "start-file が file-loaded より先に観測できること: {events:?}"
    );
    assert_eq!(
        server.request_count(),
        1,
        "同一 URL では HTTP 接続が二重化しないこと"
    );

    for (request_id, seconds) in [(101, 0.2), (102, 0.6), (103, 0.1)] {
        send_command(
            &mut writer,
            json!({"command":["seek",seconds,"absolute"],"request_id":request_id}),
        )
        .await;
        let response = wait_response(&mut reader, &mut events, request_id).await;
        assert_eq!(response["error"], "success");
    }
    send_command(
        &mut writer,
        json!({"command":["frame-step"],"request_id":104}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 104).await;
    assert_eq!(response["error"], "success");
    send_command(&mut writer, json!({"command":["quit"],"request_id":105})).await;
    let response = wait_response(&mut reader, &mut events, 105).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn p9f_manifest_002_rejects_file_scheme_and_control_character_headers() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "phase9f-manifest-security");
    let mut child = spawn_player(&endpoint, &[]);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    for (request_id, manifest) in [
        (
            110,
            json!({"video":{"url":"file:///tmp/passwd","headers":{}}}),
        ),
        (
            111,
            json!({"video":{"url":"http://127.0.0.1/never","headers":{"X-Test":"ok\r\nInjected: yes"}}}),
        ),
    ] {
        send_command(
            &mut writer,
            json!({"command":["load-manifest", manifest, "replace"],"request_id":request_id}),
        )
        .await;
        let response = wait_response(&mut reader, &mut events, request_id).await;
        assert_eq!(response["error"], "invalid parameter");
        let end_file = wait_event_named(
            &mut reader,
            &mut events,
            "end-file",
            100,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(end_file["reason"], "error");
    }
    send_command(&mut writer, json!({"command":["quit"],"request_id":112})).await;
    let response = wait_response(&mut reader, &mut events, 112).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn issue_428_default_sid_no_and_video_switch_reset_vs_same_url_preserve() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("black.mp4");
    generate_black_mp4(&media);
    let media_bytes = std::fs::read(&media).unwrap();
    let vtt_en = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nEN\n".to_vec();
    let vtt_ja = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nJA\n".to_vec();
    let server = StaticHttpServer::start(vec![
        ("/video1.mp4".to_string(), media_bytes.clone(), "video/mp4"),
        ("/video2.mp4".to_string(), media_bytes, "video/mp4"),
        ("/en.vtt".to_string(), vtt_en, "text/vtt"),
        ("/ja.vtt".to_string(), vtt_ja, "text/vtt"),
    ]);
    let manifest1 = json!({
        "title": "video1",
        "duration_seconds": 1.2,
        "video": { "url": server.url("/video1.mp4"), "headers": {} },
        "subtitles": [
            { "language": "en", "extension": "vtt", "url": server.url("/en.vtt"), "automatic": false },
            { "language": "ja", "extension": "vtt", "url": server.url("/ja.vtt"), "automatic": false }
        ]
    });
    let manifest2 = json!({
        "title": "video2",
        "duration_seconds": 1.2,
        "video": { "url": server.url("/video2.mp4"), "headers": {} },
        "subtitles": [
            { "language": "en", "extension": "vtt", "url": server.url("/en.vtt"), "automatic": false }
        ]
    });

    let endpoint = endpoint(temp.path(), "issue-428-sid-default-and-reset");
    let mut child = spawn_player(&endpoint, &["--sid=no".to_string()]);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    // 1. 再生開始直後は sid == "no" かつ全字幕トラックが非選択であること
    send_command(
        &mut writer,
        json!({"command":["load-manifest", manifest1, "replace"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 2, "sid").await,
        "no"
    );
    let tracks = get_property(&mut reader, &mut writer, &mut events, 3, "track-list").await;
    let tracks = tracks.as_array().expect("track-list は配列");
    assert_eq!(tracks.len(), 2);
    assert!(
        tracks.iter().all(|t| t["selected"] == false),
        "既定 sid=no では全字幕トラックが非選択であること: {tracks:?}"
    );

    // 2. 字幕トラック 2 を選択後、別動画の load-manifest で "no" へリセットされること
    set_property(&mut reader, &mut writer, &mut events, 4, "sid", json!(2)).await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 5, "sid").await,
        2
    );

    send_command(
        &mut writer,
        json!({"command":["load-manifest", manifest2, "replace"],"request_id":6}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 6).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 7, "sid").await,
        "no",
        "別動画への load-manifest 切替後は sid が \"no\" にリセットされること"
    );

    // 3. loadfile 経路: 同一 URL 再ロードでは sid を維持し、別 URL 切替では "no" へリセットすること
    let url1 = server.url("/video1.mp4");
    let url2 = server.url("/video2.mp4");
    send_command(
        &mut writer,
        json!({"command":["loadfile", url1, "replace"],"request_id":8}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 8).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;

    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        9,
        "sid",
        json!("auto"),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 10, "sid").await,
        "auto"
    );

    // 同一 URL 再ロード（画質変更リロード相当）では sid を維持する
    send_command(
        &mut writer,
        json!({"command":["loadfile", url1, "replace"],"request_id":11}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 11).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 12, "sid").await,
        "auto",
        "同一 URL の再ロードでは sid を維持すること"
    );

    // 別 URL への切替では "no" へリセットする
    send_command(
        &mut writer,
        json!({"command":["loadfile", url2, "replace"],"request_id":13}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 13).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 14, "sid").await,
        "no",
        "別 URL への loadfile 切替では sid が \"no\" へリセットされること"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":15})).await;
    let response = wait_response(&mut reader, &mut events, 15).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn issue_428_startup_sid_cli_override_applies_to_initial_load_and_resets_on_switch() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("black.mp4");
    generate_black_mp4(&media);
    let media_bytes = std::fs::read(&media).unwrap();
    let vtt_en = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nEN\n".to_vec();
    let vtt_ja = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nJA\n".to_vec();
    let server = StaticHttpServer::start(vec![
        ("/video1.mp4".to_string(), media_bytes.clone(), "video/mp4"),
        ("/video2.mp4".to_string(), media_bytes, "video/mp4"),
        ("/en.vtt".to_string(), vtt_en, "text/vtt"),
        ("/ja.vtt".to_string(), vtt_ja, "text/vtt"),
    ]);

    // 1. --sid=2 で起動し、初回 load-manifest でトラック 2 が選択され、2 本目で "no" に戻ること
    let manifest1 = json!({
        "title": "video1",
        "duration_seconds": 1.2,
        "video": { "url": server.url("/video1.mp4"), "headers": {} },
        "subtitles": [
            { "language": "en", "extension": "vtt", "url": server.url("/en.vtt"), "automatic": false },
            { "language": "ja", "extension": "vtt", "url": server.url("/ja.vtt"), "automatic": false }
        ]
    });
    let manifest2 = json!({
        "title": "video2",
        "duration_seconds": 1.2,
        "video": { "url": server.url("/video2.mp4"), "headers": {} },
        "subtitles": [
            { "language": "en", "extension": "vtt", "url": server.url("/en.vtt"), "automatic": false },
            { "language": "ja", "extension": "vtt", "url": server.url("/ja.vtt"), "automatic": false }
        ]
    });

    let ep_manifest = endpoint(temp.path(), "issue-428-startup-sid-manifest");
    let mut child = spawn_player(&ep_manifest, &["--sid=2".to_string()]);
    let stream = connect_ipc(&ep_manifest).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["load-manifest", manifest1, "replace"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 2, "sid").await,
        2,
        "初回 load-manifest で起動引数 --sid=2 が有効化されること"
    );
    let tracks = get_property(&mut reader, &mut writer, &mut events, 3, "track-list").await;
    let tracks = tracks.as_array().expect("track-list は配列");
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0]["selected"], false);
    assert_eq!(tracks[1]["selected"], true);

    send_command(
        &mut writer,
        json!({"command":["load-manifest", manifest2, "replace"],"request_id":4}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 4).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader,
        &mut events,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 5, "sid").await,
        "no",
        "2 本目の load-manifest では sid が \"no\" へリセットされること"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":6})).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 6).await["error"],
        "success"
    );
    assert_child_exits(&mut child);

    // 2. --sid=auto で起動し、初回 loadfile（yt-dlp 経由）で自動選択が有効になること
    let ytdlp_manifest = json!({
        "title": "ytdl-initial",
        "duration": 1.2,
        "format_id": "v",
        "requested_formats": [{
            "url": server.url("/video1.mp4"),
            "format_id": "v",
            "protocol": "http",
            "ext": "mp4",
            "vcodec": "avc1",
            "acodec": "none",
            "width": 96,
            "height": 64,
            "fps": 10.0
        }],
        "subtitles": {
            "en": [{"url": server.url("/en.vtt"), "ext": "vtt"}],
            "ja": [{"url": server.url("/ja.vtt"), "ext": "vtt"}]
        }
    })
    .to_string();
    let fake = fake_ytdlp(temp.path(), &ytdlp_manifest);
    let ep_loadfile = endpoint(temp.path(), "issue-428-startup-sid-loadfile");
    let mut child2 = spawn_player(
        &ep_loadfile,
        &[
            "--ytdl=yes".to_string(),
            format!(
                "--script-opts=ytdl_hook-ytdl_path={}",
                fake.to_string_lossy()
            ),
            "--sid=auto".to_string(),
        ],
    );
    let stream2 = connect_ipc(&ep_loadfile).await;
    let (reader2, mut writer2) = tokio::io::split(stream2);
    let mut reader2 = BufReader::new(reader2);
    let mut events2 = Vec::new();

    send_command(
        &mut writer2,
        json!({"command":["loadfile","https://www.youtube.com/watch?v=first","replace"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader2, &mut events2, 1).await["error"],
        "success"
    );
    wait_event_named(
        &mut reader2,
        &mut events2,
        "file-loaded",
        100,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        get_property(&mut reader2, &mut writer2, &mut events2, 2, "sid").await,
        "auto",
        "初回 loadfile で起動引数 --sid=auto が有効化されること"
    );
    let tracks2 = get_property(&mut reader2, &mut writer2, &mut events2, 3, "track-list").await;
    let tracks2 = tracks2.as_array().expect("track-list は配列");
    assert_eq!(tracks2.len(), 2);
    assert_eq!(tracks2[0]["selected"], true);

    send_command(&mut writer2, json!({"command":["quit"],"request_id":4})).await;
    assert_eq!(
        wait_response(&mut reader2, &mut events2, 4).await["error"],
        "success"
    );
    assert_child_exits(&mut child2);
}
