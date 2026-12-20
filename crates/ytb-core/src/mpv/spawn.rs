//! mpv 起動・IPC 接続確立の下請け。エンドポイント解決・ソケット待機・
//! 失敗時の掃除・`loadfile ... replace` 送信をまとめる。
use super::ipc::IpcStream;
use super::{
    socket_timeout_error_for, spawn_error_for, IpcClient, IpcError, IpcEvent, MpvError,
    PlayerBackend,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// mpv 子プロセスを起動し、IPC ソケットの出現待ち・接続・プロパティ監視まで行う。
/// 初回 spawn と自動再起動（仕様決定 BE）の両方から使う共通経路で、
/// 失敗時は子プロセスを kill してソケット残骸を掃除してから返す。
/// `observed` は `observe_property` に渡す (id, プロパティ名) の並び。
pub(crate) async fn launch(
    program: &Path,
    backend: PlayerBackend,
    socket_path: &Path,
    args: &[String],
    observed: &[(u64, &str)],
) -> Result<(tokio::process::Child, IpcClient, mpsc::Receiver<IpcEvent>), MpvError> {
    let perf_start = crate::util::perf::enabled().then(Instant::now);
    crate::util::job_object::ensure_initialized();
    let mut mpv_cmd = tokio::process::Command::new(program);
    mpv_cmd.args(args).kill_on_drop(true);
    #[cfg(windows)]
    mpv_cmd.creation_flags(crate::util::CREATE_NO_WINDOW);
    let mut child = mpv_cmd.spawn().map_err(|e| spawn_error_for(backend, e))?;
    crate::util::job_object::assign_child(&mut child);

    let stream = match wait_for_socket(socket_path, &mut child, backend).await {
        Ok(stream) => stream,
        Err(e) => {
            cleanup_failed_spawn(&mut child, socket_path).await;
            return Err(e);
        }
    };

    let (ev_tx, ev_rx) = mpsc::channel(256);
    let ipc = IpcClient::from_stream(stream, ev_tx);
    let socket_ready_ms = perf_start.map(|t| t.elapsed().as_secs_f64() * 1000.0);

    if let Err(e) = observe_properties_and_configure_logging(&ipc, observed).await {
        cleanup_failed_spawn(&mut child, socket_path).await;
        return Err(MpvError::Ipc(e));
    }
    if let Some(t) = perf_start {
        let observe_done_ms = t.elapsed().as_secs_f64() * 1000.0;
        crate::util::perf::log_mpv_launch(socket_ready_ms.unwrap_or(0.0), observe_done_ms);
    }
    Ok((child, ipc, ev_rx))
}

/// 必須の `observe_property` 群と非必須の `request_log_messages("error")` を
/// 1 回の `command_batch` で一括送信する（SPAWN-02・仕様決定 EA 維持）。
/// `observe_property` に 1 件でも失敗があれば `Err` を返し、
/// 末尾の `request_log_messages` 失敗のみ警告ログを残して続行する。
pub(crate) async fn observe_properties_and_configure_logging(
    ipc: &IpcClient,
    observed: &[(u64, &str)],
) -> Result<(), IpcError> {
    let mut commands: Vec<Vec<serde_json::Value>> = Vec::with_capacity(observed.len() + 1);
    for (id, name) in observed {
        commands.push(vec![json!("observe_property"), json!(id), json!(name)]);
    }
    commands.push(vec![json!("request_log_messages"), json!("error")]);

    let mut results = ipc.command_batch(commands).await?;
    let log_res = results.pop();
    for res in results {
        res?;
    }
    if let Some(Err(e)) = log_res {
        tracing::warn!(
            error = %e,
            "mpv request_log_messages の設定に失敗（診断ログなしで続行）"
        );
    }
    Ok(())
}

/// 必須の `observe_property` 群を 1 バッチで送信し、1 件でも失敗があればエラーを返す。
#[cfg(test)]
pub(crate) async fn observe_properties(
    ipc: &IpcClient,
    observed: &[(u64, &str)],
) -> Result<(), IpcError> {
    let commands: Vec<Vec<serde_json::Value>> = observed
        .iter()
        .map(|(id, name)| vec![json!("observe_property"), json!(id), json!(name)])
        .collect();
    let results = ipc.command_batch(commands).await?;
    for res in results {
        res?;
    }
    Ok(())
}

/// 再生開始失敗の原因診断（FR-95、仕様決定 EA）向けに、mpv の IPC 接続直後・
/// `loadfile` 前にログ購読（`request_log_messages("error")`）のみを送る。
/// 非必須コマンドであり、失敗しても警告ログのみ記録して起動を継続する
/// （古い mpv や非対応環境でも起動自体は止めない退避動作）。
/// `ytdl-raw-options` への `verbose=` 追加は通常起動のオーバーヘッドを避けるため、
/// 初回リトライ時に `enable_ytdl_verbose_once` で遅延付与する（#238）。
#[cfg(test)]
pub(crate) async fn configure_ytdl_logging(ipc: &IpcClient) {
    if let Err(e) = ipc
        .command(vec![json!("request_log_messages"), json!("error")])
        .await
    {
        tracing::warn!(
            error = %e,
            "mpv request_log_messages の設定に失敗（診断ログなしで続行）"
        );
    }
}

/// 初回のロード失敗リトライ時のみ 1 回だけ `ytdl-raw-options` へ `verbose=` を追記する（#238）。
/// `enabled` が既に `true` なら何も送らず `false` を返す。
/// 送信自体が失敗しても警告ログのみでリトライを継続する。
pub(crate) async fn enable_ytdl_verbose_once(enabled: &AtomicBool, ipc: &IpcClient) -> bool {
    if enabled.swap(true, Ordering::AcqRel) {
        return false;
    }
    if let Err(e) = ipc
        .command(vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("append"),
            json!("verbose="),
        ])
        .await
    {
        tracing::warn!(
            error = %e,
            "mpv ytdl-raw-options への verbose 追加に失敗（詳細警告なしで続行）"
        );
    }
    true
}

/// mpv プロセスが IPC ソケットを作るまでの待ち時間。
const SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// ソケット出現の初期ポーリング間隔（2ms → 4ms → 8ms → 上限 12ms）。
const SOCKET_POLL_INITIAL: Duration = Duration::from_millis(2);
/// ソケット出現ポーリング間隔の上限。
const SOCKET_POLL_MAX: Duration = Duration::from_millis(12);

fn next_socket_backoff(current: Duration) -> Duration {
    (current * 2).min(SOCKET_POLL_MAX)
}

/// mpv に `loadfile <url> replace <options>` を送る。
/// mpv 0.38 で `index` 引数が options の前に挿入された（`loadfile url flags index
/// options`）ため、先に 4 引数形を試し、`invalid parameter` なら旧 3 引数形へ
/// フォールバックする。`mpv-version` 文字列はディストリ由来のハッシュ表示に
/// なることがあるため、バージョン解析ではなく応答エラーで分岐する。
pub(crate) async fn loadfile_replace(
    ipc: &IpcClient,
    url: &str,
    options: serde_json::Value,
) -> Result<(), IpcError> {
    let res = ipc
        .command(vec![
            json!("loadfile"),
            json!(url),
            json!("replace"),
            json!(-1),
            options.clone(),
        ])
        .await;
    match res {
        Err(IpcError::Mpv(msg)) if msg == "invalid parameter" => ipc
            .command(vec![
                json!("loadfile"),
                json!(url),
                json!("replace"),
                options,
            ])
            .await
            .map(|_| ()),
        other => other.map(|_| ()),
    }
}

/// mpv IPC エンドポイントのパス。Linux は Unix ドメインソケット、
/// Windows は名前付きパイプ（`--input-ipc-server` が OS ごとに解釈する）。
#[cfg(unix)]
pub(crate) fn ipc_endpoint(socket_dir: &Path, instance_id: u32) -> PathBuf {
    socket_dir.join(format!("mpv-{instance_id}.sock"))
}

/// Windows の名前付きパイプはファイルシステムに実体を持たず `\\.\pipe\` 仮想
/// 名前空間に置かれる。アプリ多重起動でパイプ名が衝突しないよう PID を混ぜる。
#[cfg(windows)]
pub(crate) fn ipc_endpoint(_socket_dir: &Path, instance_id: u32) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\yt-browser-mpv-{instance_id}-{}",
        std::process::id()
    ))
}

/// mpv の IPC ソケット出現を待ち、接続済み `UnixStream` をそのまま返す。
/// プロセスが早期終了した場合はタイムアウトではなく起動失敗として扱えるよう、
/// 子プロセスの終了も併せて監視する。
/// ポーリング間隔は 2ms → 4ms → 8ms → 上限 12ms の段階バックオフとする（全体上限 5 秒）。
#[cfg(unix)]
pub(crate) async fn wait_for_socket(
    socket_path: &Path,
    child: &mut tokio::process::Child,
    backend: PlayerBackend,
) -> Result<IpcStream, MpvError> {
    use std::io::ErrorKind;

    let deadline = Instant::now() + SOCKET_WAIT_TIMEOUT;
    let mut backoff = SOCKET_POLL_INITIAL;
    loop {
        match tokio::net::UnixStream::connect(socket_path).await {
            Ok(stream) => return Ok(stream),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(MpvError::Ipc(IpcError::Io(e))),
        }
        if let Some(status) = child.try_wait().ok().flatten() {
            return Err(spawn_error_for(
                backend,
                std::io::Error::other(format!(
                    "{backend} がソケット作成前に終了しました: {status}"
                )),
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(socket_timeout_error_for(backend));
        }
        let wait = backoff.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(wait).await;
        backoff = next_socket_backoff(backoff);
    }
}

/// Windows 版の待機。名前付きパイプは `Path::exists` で確実に検出できないため、
/// 実際に接続を試み、成功した `NamedPipeClient` を破棄せずそのまま返して
/// `IpcClient::from_stream` へ引き渡す。`ERROR_FILE_NOT_FOUND` (2) および
/// `ERROR_PIPE_BUSY` (231) を段階バックオフ（2ms → 4ms → 8ms → 上限 12ms）で
/// リトライし、全体上限 5 秒で打ち切る。
#[cfg(windows)]
pub(crate) async fn wait_for_socket(
    socket_path: &Path,
    child: &mut tokio::process::Child,
    backend: PlayerBackend,
) -> Result<IpcStream, MpvError> {
    use tokio::net::windows::named_pipe::ClientOptions;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PIPE_BUSY: i32 = 231;

    let deadline = Instant::now() + SOCKET_WAIT_TIMEOUT;
    let mut backoff = SOCKET_POLL_INITIAL;
    loop {
        match ClientOptions::new().open(socket_path) {
            Ok(pipe) => return Ok(pipe),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY)
                ) => {}
            Err(e) => return Err(MpvError::Ipc(IpcError::Io(e))),
        }
        if let Some(status) = child.try_wait().ok().flatten() {
            return Err(spawn_error_for(
                backend,
                std::io::Error::other(format!("{backend} がパイプ作成前に終了しました: {status}")),
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(socket_timeout_error_for(backend));
        }
        let wait = backoff.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(wait).await;
        backoff = next_socket_backoff(backoff);
    }
}

/// 起動途中で失敗した mpv を掃除する。kill で確実に回収し、Unix ではソケット残骸を消す。
pub(crate) async fn cleanup_failed_spawn(child: &mut tokio::process::Child, socket_path: &Path) {
    let _ = child.kill().await;
    let _ = child.wait().await;
    #[cfg(unix)]
    let _ = tokio::fs::remove_file(socket_path).await;
    #[cfg(not(unix))]
    let _ = socket_path;
}

#[cfg(test)]
mod tests {
    use super::{next_socket_backoff, SOCKET_POLL_INITIAL, SOCKET_POLL_MAX};
    use std::time::Duration;

    /// SPAWN-01: ソケット待機の段階バックオフが 2ms → 4ms → 8ms → 上限 12ms で推移する。
    #[test]
    fn socket_backoff_steps_and_caps_at_12ms() {
        let mut d = SOCKET_POLL_INITIAL;
        assert_eq!(d, Duration::from_millis(2));
        d = next_socket_backoff(d);
        assert_eq!(d, Duration::from_millis(4));
        d = next_socket_backoff(d);
        assert_eq!(d, Duration::from_millis(8));
        d = next_socket_backoff(d);
        assert_eq!(d, SOCKET_POLL_MAX);
        assert_eq!(d, Duration::from_millis(12));
        d = next_socket_backoff(d);
        assert_eq!(d, Duration::from_millis(12));
    }

    /// Unix / Windows 双方のテストモジュールから共有する OS 非依存の疑似応答ループと検証ケース。
    mod shared_ipc_tests {
        use crate::mpv::spawn::{
            configure_ytdl_logging, enable_ytdl_verbose_once, observe_properties,
        };
        use crate::mpv::{IpcClient, IpcError};
        use crate::util::lock;
        use serde_json::{json, Value};
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
        use tokio::task::JoinHandle;

        /// 受信コマンドを記録し、`replies` の応答を順に返して終端で切断する。
        pub(super) async fn serve_fake_replies<R, W>(
            reader: R,
            mut writer: W,
            replies: &'static [&'static str],
            received: Arc<Mutex<Vec<Value>>>,
        ) where
            R: AsyncRead + Unpin + Send,
            W: AsyncWrite + Unpin + Send,
        {
            let mut lines = BufReader::new(reader).lines();
            let mut count = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                let req_id = v["request_id"].as_u64().unwrap();
                lock(&received).push(v["command"].clone());
                let error = replies[count.min(replies.len() - 1)];
                count += 1;
                let reply = json!({"request_id": req_id, "error": error});
                writer
                    .write_all((reply.to_string() + "\n").as_bytes())
                    .await
                    .unwrap();
                if count >= replies.len() {
                    break;
                }
            }
        }

        pub(super) async fn case_configure_ytdl_logging_sends_log_messages_only_and_tolerates_errors(
            client: &IpcClient,
            server: JoinHandle<()>,
            received: Arc<Mutex<Vec<Value>>>,
        ) {
            configure_ytdl_logging(client).await;
            server.await.unwrap();
            assert_eq!(
                *lock(&received),
                vec![json!(["request_log_messages", "error"])]
            );
        }

        pub(super) async fn case_observe_properties_batches_and_fails_on_partial_error(
            client: &IpcClient,
            server: JoinHandle<()>,
            received: Arc<Mutex<Vec<Value>>>,
        ) {
            let err = observe_properties(client, &[(1, "pause"), (2, "bad"), (3, "volume")])
                .await
                .unwrap_err();
            server.await.unwrap();
            assert!(matches!(err, IpcError::Mpv(ref m) if m == "invalid parameter"));
            assert_eq!(
                *lock(&received),
                vec![
                    json!(["observe_property", 1, "pause"]),
                    json!(["observe_property", 2, "bad"]),
                    json!(["observe_property", 3, "volume"]),
                ]
            );
        }

        pub(super) async fn case_enable_ytdl_verbose_once_sends_only_once(
            client: &IpcClient,
            server: JoinHandle<()>,
            received: Arc<Mutex<Vec<Value>>>,
        ) {
            let flag = AtomicBool::new(false);
            assert!(enable_ytdl_verbose_once(&flag, client).await);
            assert!(!enable_ytdl_verbose_once(&flag, client).await);
            server.await.unwrap();
            assert_eq!(
                *lock(&received),
                vec![json!([
                    "change-list",
                    "ytdl-raw-options",
                    "append",
                    "verbose="
                ])]
            );
        }
    }

    /// Unix ドメインソケット疑似サーバ（UnixListener）での IPC 起動シーケンス検証。
    #[cfg(unix)]
    mod ipc_tests {
        use super::shared_ipc_tests;
        use crate::mpv::spawn::{ipc_endpoint, loadfile_replace};
        use crate::mpv::{IpcClient, IpcEvent};
        use crate::util::lock;
        use serde_json::{json, Value};
        use std::path::Path;
        use std::sync::{Arc, Mutex};
        use tokio::net::UnixListener;
        use tokio::sync::mpsc;
        use tokio::task::JoinHandle;

        /// 疑似 mpv: 受信したコマンドを記録し、`replies` の応答を順に返す。
        /// replies を返し終えたら切断する。
        async fn spawn_fake_mpv(
            sock: &Path,
            replies: &'static [&'static str],
        ) -> (JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
            let received = Arc::new(Mutex::new(Vec::new()));
            let received_task = received.clone();
            let listener = UnixListener::bind(sock).unwrap();
            let handle = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, w) = stream.into_split();
                shared_ipc_tests::serve_fake_replies(r, w, replies, received_task).await;
            });
            (handle, received)
        }

        async fn connect(sock: &Path) -> (IpcClient, mpsc::Receiver<IpcEvent>) {
            let (tx, rx) = mpsc::channel(8);
            (IpcClient::connect(sock, tx).await.unwrap(), rx)
        }

        /// mpv 0.38+ では 4 引数形が受理され、リトライは起きない。
        #[tokio::test]
        async fn loadfile_replace_uses_four_arg_form_when_accepted() {
            let dir = tempfile::tempdir().unwrap();
            let sock = ipc_endpoint(dir.path(), 0);
            let (server, received) = spawn_fake_mpv(&sock, &["success"]).await;
            let (client, _rx) = connect(&sock).await;
            loadfile_replace(&client, "http://example/v", json!({"start": "1.5"}))
                .await
                .unwrap();
            server.await.unwrap();
            let received = lock(&received).clone();
            assert_eq!(received.len(), 1);
            // [loadfile, url, "replace", -1(index), {options}]
            let cmd = received[0].as_array().unwrap();
            assert_eq!(cmd.len(), 5);
            assert_eq!(cmd[0], json!("loadfile"));
            assert_eq!(cmd[2], json!("replace"));
            assert_eq!(cmd[3], json!(-1));
            assert_eq!(cmd[4], json!({"start": "1.5"}));
        }

        /// invalid parameter 応答では旧 3 引数形にフォールバックする。
        #[tokio::test]
        async fn loadfile_replace_falls_back_to_legacy_args() {
            let dir = tempfile::tempdir().unwrap();
            let sock = ipc_endpoint(dir.path(), 0);
            let (server, received) = spawn_fake_mpv(&sock, &["invalid parameter", "success"]).await;
            let (client, _rx) = connect(&sock).await;
            loadfile_replace(&client, "http://example/v", json!({"start": "1.5"}))
                .await
                .unwrap();
            server.await.unwrap();
            let received = lock(&received).clone();
            assert_eq!(received.len(), 2);
            // 2 回目は [loadfile, url, "replace", {options}]（index なし）
            let retry = received[1].as_array().unwrap();
            assert_eq!(retry.len(), 4);
            assert_eq!(retry[3], json!({"start": "1.5"}));
        }

        /// DB-ED-09: `configure_ytdl_logging` が通常起動時は `request_log_messages("error")` のみ送り
        /// （`verbose=` は送らない）、応答エラー時も起動処理を止めない（仕様決定 EA・#238）。
        #[tokio::test]
        async fn configure_ytdl_logging_sends_log_messages_only_and_tolerates_errors() {
            let dir = tempfile::tempdir().unwrap();
            let sock = ipc_endpoint(dir.path(), 1);
            let (server, received) = spawn_fake_mpv(&sock, &["property unavailable"]).await;
            let (client, _rx) = connect(&sock).await;
            shared_ipc_tests::case_configure_ytdl_logging_sends_log_messages_only_and_tolerates_errors(
                &client, server, received,
            )
            .await;
        }

        /// SPAWN-02: `observe_properties` が全件一括送信し、1 件でもエラーがあれば Err を返す。
        #[tokio::test]
        async fn observe_properties_batches_and_fails_on_partial_error() {
            let dir = tempfile::tempdir().unwrap();
            let sock = ipc_endpoint(dir.path(), 2);
            let (server, received) =
                spawn_fake_mpv(&sock, &["success", "invalid parameter", "success"]).await;
            let (client, _rx) = connect(&sock).await;
            shared_ipc_tests::case_observe_properties_batches_and_fails_on_partial_error(
                &client, server, received,
            )
            .await;
        }

        /// SPAWN-03: `enable_ytdl_verbose_once` は初回リトライ時のみ 1 回だけ
        /// `change-list ytdl-raw-options append verbose=` を送信し、2 回目以降は重複送信しない。
        #[tokio::test]
        async fn enable_ytdl_verbose_once_sends_only_once() {
            let dir = tempfile::tempdir().unwrap();
            let sock = ipc_endpoint(dir.path(), 3);
            let (server, received) = spawn_fake_mpv(&sock, &["invalid parameter"]).await;
            let (client, _rx) = connect(&sock).await;
            shared_ipc_tests::case_enable_ytdl_verbose_once_sends_only_once(
                &client, server, received,
            )
            .await;
        }
    }

    /// Windows 向け IPC 疑似サーバ（NamedPipeServer）での診断コマンド送出・退避確認。
    #[cfg(windows)]
    mod win_ipc_tests {
        use super::shared_ipc_tests;
        use crate::mpv::spawn::observe_properties_and_configure_logging;
        use crate::mpv::{IpcClient, IpcError};
        use crate::util::lock;
        use serde_json::{json, Value};
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::net::windows::named_pipe::ServerOptions;
        use tokio::sync::mpsc;
        use tokio::task::JoinHandle;

        fn test_pipe_path() -> PathBuf {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            PathBuf::from(format!(
                r"\\.\pipe\yt-browser-spawn-test-{}-{n}",
                std::process::id()
            ))
        }

        async fn spawn_fake_pipe_mpv(
            pipe: &Path,
            replies: &'static [&'static str],
        ) -> (JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
            let server = ServerOptions::new().create(pipe).unwrap();
            let received = Arc::new(Mutex::new(Vec::new()));
            let received_task = received.clone();
            let handle = tokio::spawn(async move {
                server.connect().await.unwrap();
                let (r, w) = tokio::io::split(server);
                shared_ipc_tests::serve_fake_replies(r, w, replies, received_task).await;
            });
            (handle, received)
        }

        /// DB-ED-10: Windows 名前付きパイプ上で `configure_ytdl_logging` が通常起動時に
        /// `request_log_messages("error")` のみを送り（`verbose=` は送らない）、
        /// エラー応答でもパニック・中断せず続行する（仕様決定 EA・#238）。
        #[tokio::test]
        async fn configure_ytdl_logging_sends_log_messages_only_and_tolerates_errors() {
            let pipe = test_pipe_path();
            let (handle, received) = spawn_fake_pipe_mpv(&pipe, &["property unavailable"]).await;
            let (tx, _rx) = mpsc::channel(8);
            let client = IpcClient::connect(&pipe, tx).await.unwrap();
            shared_ipc_tests::case_configure_ytdl_logging_sends_log_messages_only_and_tolerates_errors(
                &client, handle, received,
            )
            .await;
        }

        /// SPAWN-02: Windows 名前付きパイプ上で `observe_properties` が全件一括送信し、
        /// 1 件でもエラーがあれば Err を返す。
        #[tokio::test]
        async fn observe_properties_batches_and_fails_on_partial_error() {
            let pipe = test_pipe_path();
            let (handle, received) =
                spawn_fake_pipe_mpv(&pipe, &["success", "invalid parameter", "success"]).await;
            let (tx, _rx) = mpsc::channel(8);
            let client = IpcClient::connect(&pipe, tx).await.unwrap();
            shared_ipc_tests::case_observe_properties_batches_and_fails_on_partial_error(
                &client, handle, received,
            )
            .await;
        }

        /// SPAWN-03: Windows 名前付きパイプ上で `enable_ytdl_verbose_once` が初回リトライ時のみ
        /// 1 回だけ `verbose=` を送信し、2 回目以降は重複送信しない。
        #[tokio::test]
        async fn enable_ytdl_verbose_once_sends_only_once() {
            let pipe = test_pipe_path();
            let (handle, received) = spawn_fake_pipe_mpv(&pipe, &["invalid parameter"]).await;
            let (tx, _rx) = mpsc::channel(8);
            let client = IpcClient::connect(&pipe, tx).await.unwrap();
            shared_ipc_tests::case_enable_ytdl_verbose_once_sends_only_once(
                &client, handle, received,
            )
            .await;
        }

        /// CORE-OPT-09A: `observe_properties_and_configure_logging` は 1 バッチで送信し、
        /// `request_log_messages` 失敗は警告ログのみで続行し、`observe_property` 失敗は Err を返す。
        #[tokio::test]
        async fn observe_and_log_messages_batch_tolerates_log_error_and_fails_on_observe_error() {
            let pipe = test_pipe_path();
            let (handle, received) =
                spawn_fake_pipe_mpv(&pipe, &["success", "success", "property unavailable"]).await;
            let (tx, _rx) = mpsc::channel(8);
            let client = IpcClient::connect(&pipe, tx).await.unwrap();
            observe_properties_and_configure_logging(&client, &[(1, "pause"), (2, "volume")])
                .await
                .unwrap();
            handle.await.unwrap();
            assert_eq!(
                *lock(&received),
                vec![
                    json!(["observe_property", 1, "pause"]),
                    json!(["observe_property", 2, "volume"]),
                    json!(["request_log_messages", "error"]),
                ]
            );

            let pipe2 = test_pipe_path();
            let (handle2, _received2) =
                spawn_fake_pipe_mpv(&pipe2, &["success", "invalid parameter", "success"]).await;
            let (tx2, _rx2) = mpsc::channel(8);
            let client2 = IpcClient::connect(&pipe2, tx2).await.unwrap();
            let err =
                observe_properties_and_configure_logging(&client2, &[(1, "pause"), (2, "bad")])
                    .await
                    .unwrap_err();
            handle2.await.unwrap();
            assert!(matches!(err, IpcError::Mpv(ref m) if m == "invalid parameter"));
        }
    }
}
