use super::*;
use serde_json::json;

/// Unix / Windows 双方のテストモジュールから共有する OS 非依存の疑似サーバと検証ケース。
mod shared_tests {
    use super::*;
    use tokio::io::{AsyncRead, AsyncWrite};

    /// 疑似 mpv: コマンドを 1 つ受けて応答し、必要ならイベント行を 1 つ流す。
    pub(super) async fn serve_mpv_session<R, W>(reader: R, mut writer: W, event_line: &'static str)
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut lines = BufReader::new(reader).lines();
        if let Ok(Some(line)) = lines.next_line().await {
            let v: Value = serde_json::from_str(&line).unwrap();
            let req_id = v["request_id"].as_u64().unwrap();
            let cmd = v["command"][0].as_str().unwrap();
            let reply = if cmd == "get_property" {
                json!({"request_id": req_id, "error": "success", "data": 42.0})
            } else {
                json!({"request_id": req_id, "error": "success"})
            };
            writer
                .write_all((reply.to_string() + "\n").as_bytes())
                .await
                .unwrap();
            if !event_line.is_empty() {
                writer.write_all(event_line.as_bytes()).await.unwrap();
                writer.write_all(b"\n").await.unwrap();
            }
        }
    }

    /// 接続を受けて応答せず保持し、コマンド行を 1 件読んだら `got_tx` を通知して `drop_rx` で切断する。
    pub(super) async fn serve_disconnect_session<R, W>(
        reader: R,
        _writer: W,
        got_tx: oneshot::Sender<()>,
        drop_rx: oneshot::Receiver<()>,
    ) where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut lines = BufReader::new(reader).lines();
        if lines.next_line().await.unwrap().is_some() {
            let _ = got_tx.send(());
        }
        let _ = drop_rx.await;
    }

    /// 3 件のコマンドを受信後、逆順かつ 2 件目を mpv エラーにして応答する。
    pub(super) async fn serve_batch_reverse_replies<R, W>(reader: R, mut writer: W)
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut lines = BufReader::new(reader).lines();
        let mut reqs = Vec::new();
        for _ in 0..3 {
            let line = lines.next_line().await.unwrap().unwrap();
            reqs.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        let replies = [
            json!({"request_id": reqs[2]["request_id"], "error": "success", "data": "c"}),
            json!({"request_id": reqs[1]["request_id"], "error": "property unavailable"}),
            json!({"request_id": reqs[0]["request_id"], "error": "success", "data": 1}),
        ];
        for r in replies {
            writer
                .write_all((r.to_string() + "\n").as_bytes())
                .await
                .unwrap();
        }
        writer.flush().await.unwrap();
    }

    /// 指定行数を読み終えたら `got_tx` で通知し、`release_rx` まで接続を保持する。
    pub(super) async fn serve_hold_after_lines<R, W>(
        reader: R,
        _writer: W,
        line_count: usize,
        got_tx: oneshot::Sender<()>,
        release_rx: oneshot::Receiver<()>,
    ) where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut lines = BufReader::new(reader).lines();
        for _ in 0..line_count {
            let _ = lines.next_line().await.unwrap();
        }
        let _ = got_tx.send(());
        let _ = release_rx.await;
    }

    /// 受信側を読まずに保持し、合図後に `property-change` イベントを 1 行送出する。
    pub(super) async fn serve_stalled_event_session<R, W>(
        _reader: R,
        mut writer: W,
        allow_event_rx: oneshot::Receiver<()>,
        done_rx: oneshot::Receiver<()>,
    ) where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let _ = allow_event_rx.await;
        writer
            .write_all(br#"{"event":"property-change","id":1,"name":"pause","data":true}"#)
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
        let _ = done_rx.await;
    }

    /// 4 MiB 超過行を先に流した直後に正常応答を返す。
    pub(super) async fn serve_oversized_then_reply<R, W>(reader: R, mut writer: W)
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut lines = BufReader::new(reader).lines();
        let req_line = lines.next_line().await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&req_line).unwrap();
        let req_id = v["request_id"].as_u64().unwrap();
        let mut huge = vec![b'a'; MAX_IPC_LINE_BYTES + 128];
        huge.push(b'\n');
        writer.write_all(&huge).await.unwrap();
        let reply = json!({"request_id": req_id, "error": "success", "data": 99});
        writer
            .write_all((reply.to_string() + "\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
    }

    pub(super) async fn case_command_reply_matched_by_request_id(
        path: &Path,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, _rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        let data = client
            .command(vec![json!("get_property"), json!("volume")])
            .await
            .unwrap();
        assert_eq!(data, json!(42.0));
        server.await.unwrap();
    }

    pub(super) async fn case_property_change_is_delivered_to_event_channel(
        path: &Path,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        client
            .command(vec![json!("set_property"), json!("pause"), json!(true)])
            .await
            .unwrap();
        match rx.recv().await.unwrap() {
            IpcEvent::PropertyChange { id, name, data } => {
                assert_eq!(id, 1);
                assert_eq!(name, "time-pos");
                assert_eq!(data, json!(12.5));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        server.await.unwrap();
    }

    pub(super) async fn case_disconnect_fails_pending_and_notifies(
        path: &Path,
        got_rx: oneshot::Receiver<()>,
        drop_tx: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        // 応答の来ないコマンドを in-flight にしてから切断する
        let cmd = tokio::spawn(async move {
            client
                .command(vec![json!("get_property"), json!("pause")])
                .await
        });
        // サーバがコマンド行を読み取る＝送信完了を待ってから切断（固定待機は置かない）
        got_rx.await.unwrap();
        drop(drop_tx);
        server.await.unwrap();
        // in-flight コマンドは Closed で失敗する
        let result = tokio::time::timeout(Duration::from_secs(2), cmd)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(IpcError::Closed)));
        // 切断通知が届く
        let mut saw_disconnect = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
            if matches!(ev, IpcEvent::Disconnected) {
                saw_disconnect = true;
                break;
            }
        }
        assert!(saw_disconnect);
    }

    pub(super) async fn case_command_batch_preserves_order_and_partial_errors(
        path: &Path,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, _rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        let results = client
            .command_batch(vec![
                vec![json!("observe_property"), json!(1), json!("pause")],
                vec![json!("observe_property"), json!(2), json!("bad-prop")],
                vec![json!("observe_property"), json!(3), json!("volume")],
            ])
            .await
            .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().unwrap(), &json!(1));
        assert!(matches!(results[1], Err(IpcError::Mpv(ref m)) if m == "property unavailable"));
        assert_eq!(results[2].as_ref().unwrap(), &json!("c"));
        assert_eq!(client.pending_len(), 0);
        server.await.unwrap();
    }

    pub(super) async fn case_command_batch_empty_returns_empty(path: &Path) {
        let (tx, _rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        let res = client.command_batch(Vec::new()).await.unwrap();
        assert!(res.is_empty());
        assert_eq!(client.pending_len(), 0);
    }

    pub(super) async fn case_command_batch_timeout_cleans_pending(
        path: &Path,
        got_rx: oneshot::Receiver<()>,
        release_tx: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, _rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        let err = client
            .command_batch_with_timeout(
                vec![
                    vec![json!("observe_property"), json!(1), json!("pause")],
                    vec![json!("observe_property"), json!(2), json!("volume")],
                ],
                Duration::from_millis(50),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, IpcError::Timeout));
        assert_eq!(client.pending_len(), 0);
        let _ = got_rx.await;
        let _ = release_tx.send(());
        server.await.unwrap();
    }

    pub(super) async fn case_command_batch_cancel_drops_pending_entries(
        path: &Path,
        got_rx: oneshot::Receiver<()>,
        release_tx: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, _rx) = mpsc::channel(8);
        let client = Arc::new(IpcClient::connect(path, tx).await.unwrap());
        let c = client.clone();
        let handle = tokio::spawn(async move {
            let _ = c
                .command_batch(vec![
                    vec![json!("observe_property"), json!(1), json!("pause")],
                    vec![json!("observe_property"), json!(2), json!("volume")],
                ])
                .await;
        });
        got_rx.await.unwrap();
        assert_eq!(client.pending_len(), 2);
        handle.abort();
        let _ = handle.await;
        assert_eq!(client.pending_len(), 0);
        let _ = release_tx.send(());
        server.await.unwrap();
    }

    pub(super) async fn case_command_cancel_drops_pending_entry(
        path: &Path,
        got_rx: oneshot::Receiver<()>,
        release_tx: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, _rx) = mpsc::channel(8);
        let client = Arc::new(IpcClient::connect(path, tx).await.unwrap());
        let c = client.clone();
        let handle = tokio::spawn(async move {
            let _ = c.command(vec![json!("get_property"), json!("pause")]).await;
        });
        got_rx.await.unwrap();
        assert_eq!(client.pending_len(), 1);
        handle.abort();
        let _ = handle.await;
        assert_eq!(client.pending_len(), 0);
        let _ = release_tx.send(());
        server.await.unwrap();
    }

    pub(super) async fn case_write_timeout_sets_broken_and_keeps_reader_alive(
        path: &Path,
        allow_event_tx: oneshot::Sender<()>,
        done_tx: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        client.test_stall_write.store(true, Ordering::Release);
        let err = client
            .command_with_timeout(
                vec![json!("get_property"), json!("pause")],
                Duration::from_millis(30),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, IpcError::Timeout));
        assert_eq!(client.pending_len(), 0);

        // 後続コマンドは即 Closed
        let err2 = client
            .command(vec![json!("get_property"), json!("pause")])
            .await
            .unwrap_err();
        assert!(matches!(err2, IpcError::Closed));

        // reader タスクは維持されているためサーバからのイベントを受信できる
        let _ = allow_event_tx.send(());
        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, IpcEvent::PropertyChange { name, .. } if name == "pause"));
        assert_eq!(client.idle_for(), Duration::MAX);
        let _ = done_tx.send(());
        server.await.unwrap();
    }

    pub(super) async fn case_oversized_ipc_line_is_discarded_and_next_reply_succeeds(
        path: &Path,
        server: tokio::task::JoinHandle<()>,
    ) {
        let (tx, _rx) = mpsc::channel(8);
        let client = IpcClient::connect(path, tx).await.unwrap();
        let res = client
            .command(vec![json!("get_property"), json!("volume")])
            .await
            .unwrap();
        assert_eq!(res, json!(99));
        server.await.unwrap();
    }
}

/// 転送層の疑似サーバは OS ごとに別実装（Unix は UnixListener、Windows は
/// NamedPipeServer）なので、テストモジュールも cfg で分割する。
#[cfg(unix)]
mod unix_tests {
    use super::shared_tests;
    use std::future::Future;
    use std::path::Path;
    use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    fn spawn_session<F, Fut>(sock: &Path, session: F) -> JoinHandle<()>
    where
        F: FnOnce(OwnedReadHalf, OwnedWriteHalf) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = UnixListener::bind(sock).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, w) = stream.into_split();
            session(r, w).await;
        })
    }

    #[tokio::test]
    async fn command_reply_matched_by_request_id() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("t.sock");
        let server = spawn_session(&sock, |r, w| shared_tests::serve_mpv_session(r, w, ""));
        shared_tests::case_command_reply_matched_by_request_id(&sock, server).await;
    }

    #[tokio::test]
    async fn property_change_is_delivered_to_event_channel() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("t.sock");
        let server = spawn_session(&sock, |r, w| {
            shared_tests::serve_mpv_session(
                r,
                w,
                r#"{"event":"property-change","id":1,"name":"time-pos","data":12.5}"#,
            )
        });
        shared_tests::case_property_change_is_delivered_to_event_channel(&sock, server).await;
    }

    #[tokio::test]
    async fn disconnect_fails_pending_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("t.sock");
        let (drop_tx, drop_rx) = oneshot::channel::<()>();
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let server = spawn_session(&sock, move |r, w| {
            shared_tests::serve_disconnect_session(r, w, got_tx, drop_rx)
        });
        shared_tests::case_disconnect_fails_pending_and_notifies(&sock, got_rx, drop_tx, server)
            .await;
    }

    /// IPC-BATCH-01: 複数コマンドを単一バッチで送信し、順不同応答や部分エラーを
    /// 入力順に復元したうえで pending が空になることを確認する。
    #[tokio::test]
    async fn command_batch_preserves_order_and_partial_errors() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("batch.sock");
        let server = spawn_session(&sock, shared_tests::serve_batch_reverse_replies);
        shared_tests::case_command_batch_preserves_order_and_partial_errors(&sock, server).await;
    }

    /// IPC-BATCH-02: 空バッチは通信せず空 Vec を返す。
    #[tokio::test]
    async fn command_batch_empty_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("batch-empty.sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        shared_tests::case_command_batch_empty_returns_empty(&sock).await;
    }

    /// IPC-BATCH-03: バッチ全体タイムアウト時に Err(IpcError::Timeout) を返し、
    /// Drop ガードで未完了 request_id をすべて pending から削除する。
    #[tokio::test]
    async fn command_batch_timeout_cleans_pending() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("batch-timeout.sock");
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = spawn_session(&sock, move |r, w| {
            shared_tests::serve_hold_after_lines(r, w, 2, got_tx, release_rx)
        });
        shared_tests::case_command_batch_timeout_cleans_pending(&sock, got_rx, release_tx, server)
            .await;
    }

    /// IPC-BATCH-04: in-flight の command_batch future がキャンセル（drop）されたとき、
    /// Drop ガードで未完了 request_id をすべて pending から削除する。
    #[tokio::test]
    async fn command_batch_cancel_drops_pending_entries() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("batch-cancel.sock");
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = spawn_session(&sock, move |r, w| {
            shared_tests::serve_hold_after_lines(r, w, 2, got_tx, release_rx)
        });
        shared_tests::case_command_batch_cancel_drops_pending_entries(
            &sock, got_rx, release_tx, server,
        )
        .await;
    }

    /// B-2 回帰テスト: 単発 `command` キャンセル時も `PendingGuard` で `pending` が掃除される。
    #[tokio::test]
    async fn command_cancel_drops_pending_entry() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("single-cancel.sock");
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = spawn_session(&sock, move |r, w| {
            shared_tests::serve_hold_after_lines(r, w, 1, got_tx, release_rx)
        });
        shared_tests::case_command_cancel_drops_pending_entry(&sock, got_rx, release_tx, server)
            .await;
    }

    /// B-2 案 A 回帰テスト: 書込途中タイムアウト時に `broken` を立てて後続コマンドを即 `Closed` にしつつ
    /// `reader` タスクは維持してイベント受信できることを検証する。
    #[tokio::test]
    async fn write_timeout_sets_broken_and_keeps_reader_alive() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("write-timeout.sock");
        let (allow_event_tx, allow_event_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = spawn_session(&sock, move |r, w| {
            shared_tests::serve_stalled_event_session(r, w, allow_event_rx, done_rx)
        });
        shared_tests::case_write_timeout_sets_broken_and_keeps_reader_alive(
            &sock,
            allow_event_tx,
            done_tx,
            server,
        )
        .await;
    }

    /// B-3 回帰テスト: 4 MiB 超過行を受信しても残余を読み捨てて次行の正常応答を処理できる。
    #[tokio::test]
    async fn oversized_ipc_line_is_discarded_and_next_reply_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("oversize.sock");
        let server = spawn_session(&sock, shared_tests::serve_oversized_then_reply);
        shared_tests::case_oversized_ipc_line_is_discarded_and_next_reply_succeeds(&sock, server)
            .await;
    }
}

/// Unix 版 tests と同じ 10 ケース（および名前付きパイプ再利用 1 ケース）を NamedPipeServer で検証する。
/// パイプはファイルシステム上のパスではなく `\\.\pipe\` 名前空間の名前なので、
/// テストごとに一意の名前を生成する。
#[cfg(windows)]
mod windows_tests {
    use super::{json, mpsc, shared_tests, AtomicU64, IpcClient, Ordering};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use tokio::io::{ReadHalf, WriteHalf};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    /// 並行実行されるテスト間でパイプ名が衝突しないよう連番で一意化する。
    static PIPE_SEQ: AtomicU64 = AtomicU64::new(0);

    fn pipe_path() -> PathBuf {
        let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!(
            r"\\.\pipe\yt-browser-ipc-test-{}-{}",
            std::process::id(),
            seq
        ))
    }

    /// ServerOptions::create は同期 API なので spawn 前に作成済みにしておく
    ///（存在しないパイプへの open は BUSY ではなく即時エラーになる）。
    fn spawn_session_with<F, Fut>(server: NamedPipeServer, session: F) -> JoinHandle<()>
    where
        F: FnOnce(ReadHalf<NamedPipeServer>, WriteHalf<NamedPipeServer>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(async move {
            server.connect().await.unwrap();
            let (r, w) = tokio::io::split(server);
            session(r, w).await;
        })
    }

    fn spawn_session<F, Fut>(pipe: &Path, session: F) -> JoinHandle<()>
    where
        F: FnOnce(ReadHalf<NamedPipeServer>, WriteHalf<NamedPipeServer>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        spawn_session_with(ServerOptions::new().create(pipe).unwrap(), session)
    }

    #[tokio::test]
    async fn command_reply_matched_by_request_id() {
        let pipe = pipe_path();
        let server = spawn_session(&pipe, |r, w| shared_tests::serve_mpv_session(r, w, ""));
        shared_tests::case_command_reply_matched_by_request_id(&pipe, server).await;
    }

    #[tokio::test]
    async fn property_change_is_delivered_to_event_channel() {
        let pipe = pipe_path();
        let server = spawn_session(&pipe, |r, w| {
            shared_tests::serve_mpv_session(
                r,
                w,
                r#"{"event":"property-change","id":1,"name":"time-pos","data":12.5}"#,
            )
        });
        shared_tests::case_property_change_is_delivered_to_event_channel(&pipe, server).await;
    }

    #[tokio::test]
    async fn disconnect_fails_pending_and_notifies() {
        let pipe = pipe_path();
        let (drop_tx, drop_rx) = oneshot::channel::<()>();
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let server = spawn_session(&pipe, move |r, w| {
            shared_tests::serve_disconnect_session(r, w, got_tx, drop_rx)
        });
        shared_tests::case_disconnect_fails_pending_and_notifies(&pipe, got_rx, drop_tx, server)
            .await;
    }

    /// IPC-BATCH-01: Windows 名前付きパイプ上で複数コマンドを単一バッチ送信し、
    /// 順不同応答や部分エラーを入力順に復元したうえで pending が空になることを確認する。
    #[tokio::test]
    async fn command_batch_preserves_order_and_partial_errors() {
        let pipe = pipe_path();
        let server = spawn_session(&pipe, shared_tests::serve_batch_reverse_replies);
        shared_tests::case_command_batch_preserves_order_and_partial_errors(&pipe, server).await;
    }

    /// IPC-BATCH-02: 空バッチは通信せず空 Vec を返す。
    #[tokio::test]
    async fn command_batch_empty_returns_empty() {
        let pipe = pipe_path();
        let _server = ServerOptions::new().create(&pipe).unwrap();
        shared_tests::case_command_batch_empty_returns_empty(&pipe).await;
    }

    /// IPC-BATCH-03: バッチ全体タイムアウト時に Err(IpcError::Timeout) を返し、
    /// Drop ガードで未完了 request_id をすべて pending から削除する。
    #[tokio::test]
    async fn command_batch_timeout_cleans_pending() {
        let pipe = pipe_path();
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = spawn_session(&pipe, move |r, w| {
            shared_tests::serve_hold_after_lines(r, w, 2, got_tx, release_rx)
        });
        shared_tests::case_command_batch_timeout_cleans_pending(&pipe, got_rx, release_tx, server)
            .await;
    }

    /// IPC-BATCH-04: in-flight の command_batch future がキャンセル（drop）されたとき、
    /// Drop ガードで未完了 request_id をすべて pending から削除する。
    #[tokio::test]
    async fn command_batch_cancel_drops_pending_entries() {
        let pipe = pipe_path();
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = spawn_session(&pipe, move |r, w| {
            shared_tests::serve_hold_after_lines(r, w, 2, got_tx, release_rx)
        });
        shared_tests::case_command_batch_cancel_drops_pending_entries(
            &pipe, got_rx, release_tx, server,
        )
        .await;
    }

    /// B-2 回帰テスト: 単発 `command` キャンセル時も `PendingGuard` で `pending` が掃除される。
    #[tokio::test]
    async fn command_cancel_drops_pending_entry() {
        let pipe = pipe_path();
        let (got_tx, got_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = spawn_session(&pipe, move |r, w| {
            shared_tests::serve_hold_after_lines(r, w, 1, got_tx, release_rx)
        });
        shared_tests::case_command_cancel_drops_pending_entry(&pipe, got_rx, release_tx, server)
            .await;
    }

    /// B-2 案 A 回帰テスト: 書込途中タイムアウト時に `broken` を立てて後続コマンドを即 `Closed` にしつつ
    /// `reader` タスクは維持してイベント受信できることを検証する。
    #[tokio::test]
    async fn write_timeout_sets_broken_and_keeps_reader_alive() {
        let pipe = pipe_path();
        let pipe_server = ServerOptions::new()
            .in_buffer_size(1024)
            .out_buffer_size(1024)
            .create(&pipe)
            .unwrap();
        let (allow_event_tx, allow_event_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = spawn_session_with(pipe_server, move |r, w| {
            shared_tests::serve_stalled_event_session(r, w, allow_event_rx, done_rx)
        });
        shared_tests::case_write_timeout_sets_broken_and_keeps_reader_alive(
            &pipe,
            allow_event_tx,
            done_tx,
            server,
        )
        .await;
    }

    /// B-3 回帰テスト: 4 MiB 超過行を受信しても残余を読み捨てて次行の正常応答を処理できる。
    #[tokio::test]
    async fn oversized_ipc_line_is_discarded_and_next_reply_succeeds() {
        let pipe = pipe_path();
        let server = spawn_session(&pipe, shared_tests::serve_oversized_then_reply);
        shared_tests::case_oversized_ipc_line_is_discarded_and_next_reply_succeeds(&pipe, server)
            .await;
    }

    #[tokio::test]
    async fn from_stream_reuses_connected_pipe() {
        let pipe = pipe_path();
        let server = spawn_session(&pipe, |r, w| shared_tests::serve_mpv_session(r, w, ""));
        let stream = ClientOptions::new().open(&pipe).unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let client = IpcClient::from_stream(stream, tx);
        let res = client
            .command(vec![json!("get_property"), json!("volume")])
            .await
            .unwrap();
        assert_eq!(res, json!(42.0));
        drop(client);
        server.await.unwrap();
    }
}

mod bounded_read_tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn read_bounded_line_enforces_limit_and_preserves_next_line() {
        // ちょうど上限長 + 超過行 + 不正 UTF-8 + 次行の混在入力 + 64 KiB 超過縮小
        let mut data = Vec::new();
        data.extend_from_slice(b"exact\n");
        data.extend_from_slice(b"too_long_line\n");
        data.extend_from_slice(b"\xff\xfe\n");
        data.extend_from_slice(b"ok\r\n");
        let mut reader = BufReader::with_capacity(4, Cursor::new(data));
        let mut buf = Vec::with_capacity(IPC_SCRATCH_INIT_CAP);

        match read_bounded_line_into(&mut reader, &mut buf, 5)
            .await
            .unwrap()
        {
            BoundedLine::Line => assert_eq!(std::str::from_utf8(&buf).unwrap(), "exact"),
            _ => panic!("expected exact line"),
        }
        match read_bounded_line_into(&mut reader, &mut buf, 5)
            .await
            .unwrap()
        {
            BoundedLine::TooLong => {}
            _ => panic!("expected TooLong"),
        }
        match read_bounded_line_into(&mut reader, &mut buf, 5)
            .await
            .unwrap()
        {
            BoundedLine::InvalidUtf8 => {}
            _ => panic!("expected InvalidUtf8"),
        }
        match read_bounded_line_into(&mut reader, &mut buf, 5)
            .await
            .unwrap()
        {
            BoundedLine::Line => assert_eq!(std::str::from_utf8(&buf).unwrap(), "ok"),
            _ => panic!("expected ok line"),
        }
        match read_bounded_line_into(&mut reader, &mut buf, 5)
            .await
            .unwrap()
        {
            BoundedLine::Eof => {}
            _ => panic!("expected Eof"),
        }

        // capacity > 64 KiB のバッファが縮小されること
        let mut big = Vec::with_capacity(128 * 1024);
        shrink_scratch_if_oversized(&mut big);
        assert!(big.capacity() <= IPC_SCRATCH_SHRINK_THRESHOLD);
    }

    #[test]
    fn dispatch_line_moves_data_for_replies_and_events() {
        let (tx, mut rx) = mpsc::channel(8);
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));

        let (resp_tx, mut resp_rx) = tokio::sync::oneshot::channel();
        lock(&pending).insert(7, resp_tx);
        dispatch_line(
            r#"{"request_id":7,"error":"success","data":{"nested":[1,2]}}"#,
            &tx,
            &pending,
        );
        assert_eq!(
            resp_rx.try_recv().unwrap().unwrap(),
            json!({"nested": [1, 2]})
        );

        dispatch_line(
            r#"{"event":"property-change","id":3,"name":"time-pos","data":42.5}"#,
            &tx,
            &pending,
        );
        match rx.try_recv().unwrap() {
            IpcEvent::PropertyChange { id, name, data } => {
                assert_eq!(id, 3);
                assert_eq!(name, "time-pos");
                assert_eq!(data, IpcPropData::F64(42.5));
                assert_eq!(data, json!(42.5));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // JSON 整数は F64(f64) へ統一され、log-message / end-file は全属性を保持する
        dispatch_line(
            r#"{"event":"property-change","id":4,"name":"volume","data":100}"#,
            &tx,
            &pending,
        );
        match rx.try_recv().unwrap() {
            IpcEvent::PropertyChange { id, name, data } => {
                assert_eq!(id, 4);
                assert_eq!(name, "volume");
                assert_eq!(data, IpcPropData::F64(100.0));
                assert_eq!(data.as_f64(), Some(100.0));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        dispatch_line(
            r#"{"event":"log-message","prefix":"ytdl_hook","level":"warn","text":"property-change in text"}"#,
            &tx,
            &pending,
        );
        match rx.try_recv().unwrap() {
            IpcEvent::Event { name, data } => {
                assert_eq!(name, "log-message");
                assert_eq!(data["prefix"], json!("ytdl_hook"));
                assert_eq!(data["level"], json!("warn"));
                assert_eq!(data["text"], json!("property-change in text"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        dispatch_line(r#"{"event":"end-file","reason":"eof"}"#, &tx, &pending);
        match rx.try_recv().unwrap() {
            IpcEvent::Event { name, data } => {
                assert_eq!(name, "end-file");
                assert_eq!(data["reason"], json!("eof"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn command_batch_mixed_serializes_raw_and_json_identically() {
        let cmd1 = vec![json!("set_property"), json!("pause"), json!(false)];
        let cmd2 = vec![
            json!("load-manifest"),
            json!({
                "title": "テスト\n改行\"引用\"",
                "subtitles": [{ "url": "https://example.com/a.vtt" }],
            }),
            json!("replace"),
            json!({ "start": "12.5" }),
        ];
        let cmd3 = vec![json!("set_property"), json!("ab-loop-a"), json!("no")];

        let json_only = vec![
            IpcBatchCommand::Json(cmd1.clone()),
            IpcBatchCommand::Json(cmd2.clone()),
            IpcBatchCommand::Json(cmd3.clone()),
        ];
        let mixed = vec![
            IpcBatchCommand::Json(cmd1),
            IpcBatchCommand::RawJsonArray(serde_json::to_string(&cmd2).unwrap()),
            IpcBatchCommand::Json(cmd3),
        ];

        let (ids_json, bytes_json) = encode_batch_payload(&json_only, 42).unwrap();
        let (ids_mixed, bytes_mixed) = encode_batch_payload(&mixed, 42).unwrap();
        assert_eq!(ids_json, vec![42, 43, 44]);
        assert_eq!(ids_mixed, ids_json);
        assert_eq!(bytes_mixed, bytes_json);

        // 配列境界や生改行を欠いた不正文字列は IPC フレーム破損防止のため拒否する
        for invalid in ["", "{}", "[1,2]\n[3,4]", "[\"a\rb\"]", "[\"unclosed\""] {
            let err =
                encode_batch_payload(&[IpcBatchCommand::RawJsonArray(invalid.to_string())], 1)
                    .unwrap_err();
            assert!(
                matches!(err, IpcError::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidData),
                "unexpected error for {invalid:?}: {err:?}"
            );
        }
    }

    /// CR-06: 解釈不能な IPC 行をスキップするログには `line_len` のみを記録し、
    /// 生の行本文を一切出力しない。
    #[test]
    fn cr06_unparseable_ipc_line_logs_length_only() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        struct CaptureSubscriber {
            events: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
        }
        impl tracing::Subscriber for CaptureSubscriber {
            fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }
            fn event(&self, event: &tracing::Event<'_>) {
                struct MapVisitor(BTreeMap<String, String>);
                impl tracing::field::Visit for MapVisitor {
                    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                        self.0.insert(field.name().to_string(), value.to_string());
                    }
                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        self.0.insert(field.name().to_string(), value.to_string());
                    }
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        self.0
                            .insert(field.name().to_string(), format!("{value:?}"));
                    }
                }
                let mut visitor = MapVisitor(BTreeMap::new());
                event.record(&mut visitor);
                self.events.lock().unwrap().push(visitor.0);
            }
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
        }

        let synthetic_secret = format!("{}{}", "tok_test_", "runtime_secret_98765");
        let line = format!("{{not-json {synthetic_secret}");
        let (tx, _rx) = mpsc::channel(4);
        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: Arc::clone(&events),
        };
        tracing::subscriber::with_default(subscriber, || {
            dispatch_line(&line, &tx, &pending);
        });

        let captured = events.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let fields = &captured[0];
        assert_eq!(
            fields.get("line_len").map(String::as_str),
            Some(line.len().to_string().as_str())
        );
        assert!(!fields.contains_key("line"), "生行フィールドを出さないこと");
        assert!(
            fields.values().all(|v| !v.contains(&synthetic_secret)),
            "ログ値に生本文が含まれないこと: {fields:?}"
        );
    }
}
