use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

static ENDPOINT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 子プロセスを Drop 時に確実に終了・回収するガード。
pub struct ChildGuard(pub std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// プラットフォーム別のテスト用 IPC エンドポイントパスを生成する。
pub fn endpoint(temp: &Path, tag: &str) -> PathBuf {
    let seq = ENDPOINT_COUNTER.fetch_add(1, Ordering::Relaxed);
    #[cfg(unix)]
    {
        let _ = tag;
        // Unix ドメインソケットの SUN_LEN 上限（macOS: 103 B / Linux: 107 B）を超えないよう
        // テストごとに隔離済みの TempDir 配下で短名にする。
        temp.join(format!("ipc-{seq}.sock"))
    }
    #[cfg(windows)]
    {
        let _ = temp;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-{tag}-{}-{unique}-{seq}",
            std::process::id()
        ))
    }
}

#[cfg(unix)]
pub async fn connect_ipc(path: &Path) -> tokio::net::UnixStream {
    for _ in 0..200 {
        if let Ok(stream) = tokio::net::UnixStream::connect(path).await {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("IPC socket へ接続できません: {}", path.display());
}

#[cfg(windows)]
pub async fn connect_ipc(path: &Path) -> tokio::net::windows::named_pipe::NamedPipeClient {
    use tokio::net::windows::named_pipe::ClientOptions;

    for _ in 0..200 {
        if let Ok(stream) = ClientOptions::new().open(path) {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("IPC named pipe へ接続できません: {}", path.display());
}

pub fn spawn_player(endpoint: &Path, extra_args: &[String]) -> ChildGuard {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ytb-player"));
    command
        .arg("--idle=yes")
        .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
        .args(extra_args)
        .env("YTB_PLAYER_AUDIO", "null")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    ChildGuard(command.spawn().expect("ytb-player を起動できること"))
}

pub fn assert_child_exits(child: &mut ChildGuard) {
    for _ in 0..200 {
        if child.0.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("ytb-player が終了しません");
}

pub async fn send_command<W>(writer: &mut W, command: Value) -> String
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(&command).unwrap() + "\n";
    writer.write_all(encoded.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
    encoded
}

pub async fn send_request<W>(writer: &mut W, request_id: u64, command: Value) -> String
where
    W: AsyncWrite + Unpin,
{
    send_command(
        writer,
        json!({"command": command, "request_id": request_id}),
    )
    .await
}

pub async fn read_raw_json_line<R>(reader: &mut R, timeout: Duration) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut line = String::new();
    let read = tokio::time::timeout(timeout, reader.read_line(&mut line))
        .await
        .expect("IPC 応答がタイムアウト")
        .unwrap();
    assert!(read > 0, "IPC 接続が閉じました");
    serde_json::from_str(line.trim()).unwrap()
}

pub async fn read_json_line_with_timeout<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    timeout: Duration,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let value = read_raw_json_line(reader, timeout).await;
    if value.get("event").is_some() {
        events.push(value.clone());
    }
    value
}

pub async fn read_json_line<R>(reader: &mut R, events: &mut Vec<Value>) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    read_json_line_with_timeout(reader, events, Duration::from_secs(5)).await
}

pub async fn wait_response_with_limit<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    request_id: u64,
    max_reads: usize,
    timeout: Duration,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    for _ in 0..max_reads {
        let value = read_json_line_with_timeout(reader, events, timeout).await;
        if value.get("request_id").and_then(Value::as_u64) == Some(request_id) {
            return value;
        }
    }
    panic!("request_id={request_id} の応答がありません");
}

pub async fn wait_response<R>(reader: &mut R, events: &mut Vec<Value>, request_id: u64) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    wait_response_with_limit(reader, events, request_id, 100, Duration::from_secs(5)).await
}

pub async fn wait_response_discarding<R>(reader: &mut R, request_id: u64) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut ignored = Vec::new();
    wait_response(reader, &mut ignored, request_id).await
}

pub async fn wait_event_with_limit<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    max_reads: usize,
    timeout: Duration,
    matches: impl Fn(&Value) -> bool,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    if let Some(index) = events.iter().position(&matches) {
        return events.remove(index);
    }
    for _ in 0..max_reads {
        let value = read_json_line_with_timeout(reader, events, timeout).await;
        if matches(&value) {
            if let Some(index) = events.iter().rposition(&matches) {
                events.remove(index);
            }
            return value;
        }
    }
    panic!("期待した IPC event がありません: {events:?}");
}

pub async fn wait_event<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    matches: impl Fn(&Value) -> bool,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    wait_event_with_limit(reader, events, 100, Duration::from_secs(5), matches).await
}

pub async fn wait_event_named<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    event_name: &str,
    max_reads: usize,
    timeout: Duration,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    wait_event_with_limit(reader, events, max_reads, timeout, |value| {
        value.get("event").and_then(Value::as_str) == Some(event_name)
    })
    .await
}

pub async fn wait_file_loaded<R>(reader: &mut R, events: &mut Vec<Value>)
where
    R: AsyncBufReadExt + Unpin,
{
    let _ = wait_event_named(reader, events, "file-loaded", 100, Duration::from_secs(5)).await;
}

pub async fn quit_player<S>(stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    send_command(&mut writer, json!({"command":["quit"],"request_id":900})).await;
    let response = wait_response(&mut reader, &mut events, 900).await;
    assert_eq!(response["error"], "success");
}

pub fn property_event(name: &str, expected: Value) -> impl Fn(&Value) -> bool {
    let name = name.to_string();
    move |value| {
        value.get("event").and_then(Value::as_str) == Some("property-change")
            && value.get("name").and_then(Value::as_str) == Some(name.as_str())
            && value.get("data") == Some(&expected)
    }
}

pub async fn get_property<R, W>(
    reader: &mut R,
    writer: &mut W,
    events: &mut Vec<Value>,
    request_id: u64,
    name: &str,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWrite + Unpin,
{
    send_command(
        writer,
        json!({"command":["get_property",name],"request_id":request_id}),
    )
    .await;
    let response = wait_response(reader, events, request_id).await;
    assert_eq!(
        response["error"], "success",
        "{name} の取得に失敗: {response}"
    );
    response["data"].clone()
}

pub async fn set_property<R, W>(
    reader: &mut R,
    writer: &mut W,
    events: &mut Vec<Value>,
    request_id: u64,
    name: &str,
    value: Value,
) where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWrite + Unpin,
{
    send_command(
        writer,
        json!({"command":["set_property",name,value],"request_id":request_id}),
    )
    .await;
    let response = wait_response(reader, events, request_id).await;
    assert_eq!(
        response["error"], "success",
        "{name} の設定に失敗: {response}"
    );
}
