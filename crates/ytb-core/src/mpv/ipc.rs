//! mpv JSON IPC の送受信層（設計書 §4.1）。
//! ソケット接続、`request_id` によるコマンド/応答の対応付け、
//! 非同期イベント（property-change 等）の配送を担当する。
//!
//! 転送層は OS ごとに `imp` モジュールへ隔離する。Linux は Unix ドメイン
//! ソケット、Windows は名前付きパイプ（tokio `windows::named_pipe` で
//! 追加クレートなしに実装）。

use std::borrow::Cow;
use std::collections::HashMap;
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use crate::util::lock;

#[cfg(unix)]
pub(crate) type IpcStream = tokio::net::UnixStream;
#[cfg(windows)]
pub(crate) type IpcStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// 転送層の OS 差異を閉じ込める。`connect` または `split` がストリームを
/// 読み/書きの半端に分割して返す。以降の処理は半端の型にだけ依存する。
#[cfg(unix)]
mod imp {
    #[cfg(test)]
    use std::io;
    #[cfg(test)]
    use std::path::Path;
    use tokio::net::UnixStream;

    pub type ReadHalf = tokio::net::unix::OwnedReadHalf;
    pub type WriteHalf = tokio::net::unix::OwnedWriteHalf;

    pub fn split(stream: UnixStream) -> (ReadHalf, WriteHalf) {
        stream.into_split()
    }

    #[cfg(test)]
    pub async fn connect(path: &Path) -> io::Result<(ReadHalf, WriteHalf)> {
        Ok(split(UnixStream::connect(path).await?))
    }
}

#[cfg(windows)]
mod imp {
    #[cfg(test)]
    use std::io;
    #[cfg(test)]
    use std::path::Path;
    #[cfg(test)]
    use std::time::Duration;
    #[cfg(test)]
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::net::windows::named_pipe::NamedPipeClient;

    // NamedPipeClient には Owned 型の into_split がないため
    // tokio::io::split のジェネリック半端を使う。
    pub type ReadHalf = tokio::io::ReadHalf<NamedPipeClient>;
    pub type WriteHalf = tokio::io::WriteHalf<NamedPipeClient>;

    pub fn split(stream: NamedPipeClient) -> (ReadHalf, WriteHalf) {
        tokio::io::split(stream)
    }

    /// ERROR_PIPE_BUSY。全パイプインスタンスが使用中＝パイプ自体は存在する。
    #[cfg(test)]
    const ERROR_PIPE_BUSY: i32 = 231;
    /// BUSY 解消を待つ期限。wait_for_socket が存在を確認した直後の一時的な
    /// 混雑を越えられれば十分な値。
    #[cfg(test)]
    const CONNECT_DEADLINE: Duration = Duration::from_secs(2);
    #[cfg(test)]
    const RETRY_INITIAL: Duration = Duration::from_millis(5);
    #[cfg(test)]
    const RETRY_MAX: Duration = Duration::from_millis(50);

    #[cfg(test)]
    pub async fn connect(path: &Path) -> io::Result<(ReadHalf, WriteHalf)> {
        // 名前付きパイプの接続自体は同期 API。
        // 直前の待機プローブや別クライアントがインスタンスを占有していると
        // ERROR_PIPE_BUSY になるため、段階バックオフ（5ms→10ms→20ms→上限 50ms）で
        // 期限付きで開き直す。BUSY 以外の失敗は即返す。
        let deadline = std::time::Instant::now() + CONNECT_DEADLINE;
        let mut backoff = RETRY_INITIAL;
        loop {
            match ClientOptions::new().open(path) {
                Ok(pipe) => return Ok(split(pipe)),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return Err(e);
                    }
                    let wait = backoff.min(deadline.saturating_duration_since(now));
                    tokio::time::sleep(wait).await;
                    backoff = (backoff * 2).min(RETRY_MAX);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// mpv コマンド応答の待ち時間。loadfile 等は即時返るため十分な値。
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// mpv IPC 受信 1 行の最大バイト数（4 MiB、CWE-400 対策）。
const MAX_IPC_LINE_BYTES: usize = 4 * 1024 * 1024;
/// 受信スクラッチバッファの初期容量。
const IPC_SCRATCH_INIT_CAP: usize = 1024;
/// 受信スクラッチバッファの縮小閾値（64 KiB、CWE-400 ピークメモリ滞留対策）。
const IPC_SCRATCH_SHRINK_THRESHOLD: usize = 64 * 1024;

/// request_id → 応答待ち送信箱の対応表。
type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, IpcError>>>;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("ipc io: {0}")]
    Io(#[from] std::io::Error),
    #[error("mpv が応答せずソケットが閉じられた")]
    Closed,
    #[error("mpv 応答タイムアウト")]
    Timeout,
    #[error("mpv エラー: {0}")]
    Mpv(String),
}

/// `property-change` の型付きデータ（CORE-OPT-11）。
/// 高頻度な数値・真偽・文字列で `serde_json::Value`（特に数値やオブジェクト木）を避ける。
#[derive(Debug, Clone, PartialEq)]
pub enum IpcPropData {
    Null,
    Bool(bool),
    F64(f64),
    Str(String),
    Json(Value),
}

impl IpcPropData {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::F64(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_json(&self) -> Option<&Value> {
        match self {
            Self::Json(v) => Some(v),
            _ => None,
        }
    }
}

impl From<Value> for IpcPropData {
    fn from(v: Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Number(n) => match n.as_f64() {
                Some(f) => Self::F64(f),
                None => Self::Json(Value::Number(n)),
            },
            Value::String(s) => Self::Str(s),
            other => Self::Json(other),
        }
    }
}

impl PartialEq<Value> for IpcPropData {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Self::Null, Value::Null) => true,
            (Self::Bool(a), Value::Bool(b)) => a == b,
            (Self::F64(a), Value::Number(n)) => n.as_f64().is_some_and(|b| a == &b),
            (Self::Str(a), Value::String(b)) => a == b,
            (Self::Json(a), b) => a == b,
            _ => false,
        }
    }
}

impl<'de> Deserialize<'de> for IpcPropData {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PropVisitor;

        impl<'de> Visitor<'de> for PropVisitor {
            type Value = IpcPropData;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an mpv IPC property value")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(IpcPropData::Null)
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(IpcPropData::Bool(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(IpcPropData::F64(v as f64))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(IpcPropData::F64(v as f64))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(IpcPropData::F64(v))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(IpcPropData::Str(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(IpcPropData::Str(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                let arr: Vec<Value> =
                    Deserialize::deserialize(de::value::SeqAccessDeserializer::new(seq))?;
                Ok(IpcPropData::Json(Value::Array(arr)))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let obj: serde_json::Map<String, Value> =
                    Deserialize::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(IpcPropData::Json(Value::Object(obj)))
            }
        }

        deserializer.deserialize_any(PropVisitor)
    }
}

/// mpv から非同期に上がる行。プロパティ変化とその他イベントを区別する。
#[derive(Debug)]
pub enum IpcEvent {
    /// `observe_property` に対応する変化通知。
    PropertyChange {
        #[allow(dead_code)]
        id: u64,
        name: String,
        data: IpcPropData,
    },
    /// `end-file` や `shutdown` などのイベント。
    Event { name: String, data: Value },
    /// ソケットが切断された（mpv プロセス終了を含む）。
    Disconnected,
}

pub struct IpcClient {
    /// 書き込み半端は async の await 越えに保持するため tokio Mutex（Send）。
    writer: AsyncMutex<imp::WriteHalf>,
    pending: Arc<Mutex<PendingMap>>,
    next_request_id: AtomicU64,
    /// 受信活動の最終時刻。reader タスクが行単位で更新する。
    /// IPC 無応答ウォッチドッグ（仕様決定 BE）が「受信が止まった」かを
    /// 判定するための入力で、std Mutex で保持する（reader が同期文脈で更新）。
    last_rx: Arc<Mutex<Instant>>,
    /// 書込途中のタイムアウトやキャンセル・I/O 失敗によりフレーム境界が破損したフラグ。
    /// true の間は後続コマンドを即 `IpcError::Closed` として弾き、reader タスクは維持して
    /// ウォッチドッグ `ping()` 失敗から `respawn()` 自動復旧へ乗せる。
    broken: AtomicBool,
    /// reader タスクが EOF または I/O エラーで終了したフラグ。
    /// `IpcEvent::Disconnected` の配送や処理より先に同期参照し、
    /// 終端通知後の継続再生や残留判定の競合（陳腐化）を防ぐ。
    disconnected: Arc<AtomicBool>,
    #[cfg(test)]
    test_stall_write: AtomicBool,
    reader: tokio::task::JoinHandle<()>,
}

#[derive(Serialize)]
struct IpcCommandPayload<'a> {
    command: &'a [Value],
    request_id: u64,
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// `command_batch_mixed` へ渡す 1 コマンド要素。
/// 大容量の `load-manifest` 等は事前シリアライズ済み JSON 配列文字列（`RawJsonArray`）で
/// 渡し、`Value` 構築と二重シリアライズを回避する。
pub(crate) enum IpcBatchCommand {
    Json(Vec<Value>),
    RawJsonArray(String),
}

fn encode_batch_payload(
    commands: &[IpcBatchCommand],
    first_id: u64,
) -> Result<(Vec<u64>, Vec<u8>), IpcError> {
    use std::io::Write;

    let count = commands.len();
    let capacity: usize = commands
        .iter()
        .map(|cmd| match cmd {
            IpcBatchCommand::Json(_) => 96,
            IpcBatchCommand::RawJsonArray(raw) => raw.len() + 48,
        })
        .sum();
    let mut ids = Vec::with_capacity(count);
    let mut payload = Vec::with_capacity(capacity);
    for (i, cmd) in commands.iter().enumerate() {
        let request_id = first_id + i as u64;
        ids.push(request_id);
        match cmd {
            IpcBatchCommand::Json(args) => {
                let entry = IpcCommandPayload {
                    command: args,
                    request_id,
                };
                serde_json::to_writer(&mut payload, &entry).map_err(|e| {
                    IpcError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                })?;
                payload.push(b'\n');
            }
            IpcBatchCommand::RawJsonArray(raw) => {
                if !raw.starts_with('[')
                    || !raw.ends_with(']')
                    || raw.bytes().any(|b| b == b'\n' || b == b'\r')
                {
                    return Err(IpcError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid raw JSON array command",
                    )));
                }
                payload.extend_from_slice(br#"{"command":"#);
                payload.extend_from_slice(raw.as_bytes());
                payload.extend_from_slice(br#","request_id":"#);
                write!(&mut payload, "{request_id}").map_err(IpcError::Io)?;
                payload.extend_from_slice(b"}\n");
            }
        }
    }
    Ok((ids, payload))
}

impl IpcClient {
    /// ソケットへ接続し、読み取りタスクを起動する（テスト用）。
    /// 本番起動経路は `wait_for_socket` が返した接続済みストリームを `from_stream` で再利用する。
    #[cfg(test)]
    pub async fn connect(path: &Path, events: mpsc::Sender<IpcEvent>) -> Result<Self, IpcError> {
        let (read_half, write_half) = imp::connect(path).await?;
        Ok(Self::from_halves(read_half, write_half, events))
    }

    /// 接続済みストリーム（`wait_for_socket` が確立した Unix ソケットまたは
    /// Windows 名前付きパイプ）を破棄せずそのまま再利用して `IpcClient` を構築する。
    pub(crate) fn from_stream(stream: IpcStream, events: mpsc::Sender<IpcEvent>) -> Self {
        let (read_half, write_half) = imp::split(stream);
        Self::from_halves(read_half, write_half, events)
    }

    fn from_halves(
        read_half: imp::ReadHalf,
        write_half: imp::WriteHalf,
        events: mpsc::Sender<IpcEvent>,
    ) -> Self {
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let last_rx = Arc::new(Mutex::new(Instant::now()));
        let disconnected = Arc::new(AtomicBool::new(false));
        let reader = spawn_reader(
            read_half,
            events,
            pending.clone(),
            last_rx.clone(),
            disconnected.clone(),
        );
        Self {
            writer: AsyncMutex::new(write_half),
            pending,
            next_request_id: AtomicU64::new(1),
            last_rx,
            broken: AtomicBool::new(false),
            disconnected,
            #[cfg(test)]
            test_stall_write: AtomicBool::new(false),
            reader,
        }
    }

    /// reader タスクの切断終了またはフレーム破損により IPC が使用不能なら true。
    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire) || self.broken.load(Ordering::Acquire)
    }

    /// 直近の受信からの経過時間（ウォッチドッグの判定入力）。
    /// `broken` 点灯中はイベント受信が続いていても操作不能であるため `Duration::MAX` を返し、
    /// ウォッチドッグ `ping()` 失敗から `respawn()` 自動復旧へ確実に接続する。
    pub fn idle_for(&self) -> Duration {
        if self.broken.load(Ordering::Acquire) {
            return Duration::MAX;
        }
        lock(&self.last_rx).elapsed()
    }

    /// JSON コマンドを送り、`request_id` に対応する応答を待つ。
    /// 応答の `data` フィールドを返す（無い場合は Null）。
    pub async fn command(&self, args: Vec<Value>) -> Result<Value, IpcError> {
        self.command_with_timeout(args, COMMAND_TIMEOUT).await
    }

    async fn command_with_timeout(
        &self,
        args: Vec<Value>,
        timeout: Duration,
    ) -> Result<Value, IpcError> {
        if self.broken.load(Ordering::Acquire) {
            return Err(IpcError::Closed);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(request_id, tx);
        let _guard = PendingGuard {
            pending: self.pending.clone(),
            id: request_id,
        };

        let mut payload = Vec::with_capacity(128);
        let cmd = IpcCommandPayload {
            command: &args,
            request_id,
        };
        serde_json::to_writer(&mut payload, &cmd)
            .map_err(|e| IpcError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        payload.push(b'\n');
        self.write_payload_at(&payload, deadline).await?;

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(IpcError::Closed),
            Err(_) => Err(IpcError::Timeout),
        }
    }

    /// 複数 JSON コマンドを単一の `write_all` + `flush` でパイプライン送信し、
    /// 入力順に対応する応答列を返す。
    /// バッチ全体に単一の `COMMAND_TIMEOUT`（10 秒）を適用し、途中エラー・
    /// タイムアウト・キャンセル時も `Drop` ガードで未完了 `request_id` を
    /// `pending` から必ず削除する。
    pub async fn command_batch(
        &self,
        commands: Vec<Vec<Value>>,
    ) -> Result<Vec<Result<Value, IpcError>>, IpcError> {
        self.command_batch_with_timeout(commands, COMMAND_TIMEOUT)
            .await
    }

    /// `Json` と事前シリアライズ済み `RawJsonArray` を混在させたバッチを
    /// 単一の `write_all` + `flush` でパイプライン送信し、入力順に対応する応答列を返す。
    pub(crate) async fn command_batch_mixed(
        &self,
        commands: Vec<IpcBatchCommand>,
    ) -> Result<Vec<Result<Value, IpcError>>, IpcError> {
        self.command_batch_mixed_with_timeout(commands, COMMAND_TIMEOUT)
            .await
    }

    async fn command_batch_with_timeout(
        &self,
        commands: Vec<Vec<Value>>,
        timeout: Duration,
    ) -> Result<Vec<Result<Value, IpcError>>, IpcError> {
        let mixed = commands.into_iter().map(IpcBatchCommand::Json).collect();
        self.command_batch_mixed_with_timeout(mixed, timeout).await
    }

    async fn command_batch_mixed_with_timeout(
        &self,
        commands: Vec<IpcBatchCommand>,
        timeout: Duration,
    ) -> Result<Vec<Result<Value, IpcError>>, IpcError> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        if self.broken.load(Ordering::Acquire) {
            return Err(IpcError::Closed);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let count = commands.len();
        let first_id = self
            .next_request_id
            .fetch_add(count as u64, Ordering::Relaxed);
        let (ids, payload) = encode_batch_payload(&commands, first_id)?;

        let mut receivers = Vec::with_capacity(count);
        {
            let mut map = lock(&self.pending);
            for &request_id in &ids {
                let (tx, rx) = oneshot::channel();
                map.insert(request_id, tx);
                receivers.push(rx);
            }
        }

        // 登録直後に Drop ガードを張り、以降の await でエラー・タイムアウト・
        // キャンセルが発生しても未完了 request_id が pending に残留しないようにする。
        let _guard = PendingBatchGuard {
            pending: self.pending.clone(),
            ids,
        };

        self.write_payload_at(&payload, deadline).await?;

        let results = tokio::time::timeout_at(deadline, async {
            let mut out = Vec::with_capacity(receivers.len());
            for rx in receivers {
                match rx.await {
                    Ok(res) => out.push(res),
                    Err(_) => out.push(Err(IpcError::Closed)),
                }
            }
            out
        })
        .await
        .map_err(|_| IpcError::Timeout)?;

        Ok(results)
    }

    /// ロック待機・書込・flush を単一 `deadline` で囲み、書込途中でタイムアウト・
    /// キャンセル・I/O エラーが起きた場合は `broken` を立てて後続フレーム破損を防ぐ。
    async fn write_payload_at(
        &self,
        payload: &[u8],
        deadline: tokio::time::Instant,
    ) -> Result<(), IpcError> {
        let mut writer = tokio::time::timeout_at(deadline, self.writer.lock())
            .await
            .map_err(|_| IpcError::Timeout)?;
        if self.broken.load(Ordering::Acquire) {
            return Err(IpcError::Closed);
        }
        let mut write_guard = WriteGuard {
            broken: &self.broken,
            armed: true,
        };
        tokio::time::timeout_at(deadline, async {
            #[cfg(test)]
            if self.test_stall_write.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            writer.write_all(payload).await?;
            writer.flush().await?;
            Ok::<(), std::io::Error>(())
        })
        .await
        .map_err(|_| IpcError::Timeout)??;
        write_guard.armed = false;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        lock(&self.pending).len()
    }
}

/// 単発 `command` で登録した `request_id` を終了・タイムアウト・キャンセル時に掃除する Drop ガード。
struct PendingGuard {
    pending: Arc<Mutex<PendingMap>>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock(&self.pending).remove(&self.id);
    }
}

/// 書込途中でタイムアウト・キャンセル・I/O 失敗した際に `broken` を立てる Drop ガード。
struct WriteGuard<'a> {
    broken: &'a AtomicBool,
    armed: bool,
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.broken.store(true, Ordering::Release);
        }
    }
}

/// `command_batch` で登録した `request_id` を終了経路を問わず掃除する Drop ガード。
struct PendingBatchGuard {
    pending: Arc<Mutex<PendingMap>>,
    ids: Vec<u64>,
}

impl Drop for PendingBatchGuard {
    fn drop(&mut self) {
        let mut map = lock(&self.pending);
        for id in &self.ids {
            map.remove(id);
        }
    }
}

enum BoundedLine {
    Line,
    TooLong,
    InvalidUtf8,
    Eof,
}

fn shrink_scratch_if_oversized(buf: &mut Vec<u8>) {
    if buf.capacity() > IPC_SCRATCH_SHRINK_THRESHOLD {
        *buf = Vec::with_capacity(IPC_SCRATCH_INIT_CAP);
    }
}

/// 1 行上限 `max_bytes` 付きで改行区切り行を呼び出し元のスクラッチ `buf` へ読み取る（CWE-400 対策・CORE-OPT-11）。
/// 上限を超過した行はメモリを解放しつつ次の `\n` まで読み捨て、後続行と結合させない。
async fn read_bounded_line_into<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let mut too_long = false;
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if !saw_any {
                return Ok(BoundedLine::Eof);
            }
            if too_long {
                shrink_scratch_if_oversized(buf);
                return Ok(BoundedLine::TooLong);
            }
            break;
        }
        saw_any = true;
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !too_long {
                if buf.len().saturating_add(pos) > max_bytes {
                    too_long = true;
                    buf.clear();
                    shrink_scratch_if_oversized(buf);
                } else {
                    buf.extend_from_slice(&available[..pos]);
                }
            }
            reader.consume(pos + 1);
            if too_long {
                return Ok(BoundedLine::TooLong);
            }
            break;
        } else {
            let len = available.len();
            if !too_long {
                if buf.len().saturating_add(len) > max_bytes {
                    too_long = true;
                    buf.clear();
                    shrink_scratch_if_oversized(buf);
                } else {
                    buf.extend_from_slice(available);
                }
            }
            reader.consume(len);
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if std::str::from_utf8(buf).is_err() {
        shrink_scratch_if_oversized(buf);
        return Ok(BoundedLine::InvalidUtf8);
    }
    Ok(BoundedLine::Line)
}

fn spawn_reader(
    read: imp::ReadHalf,
    events: mpsc::Sender<IpcEvent>,
    pending: Arc<Mutex<PendingMap>>,
    last_rx: Arc<Mutex<Instant>>,
    disconnected: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(read);
        let mut buf = Vec::with_capacity(IPC_SCRATCH_INIT_CAP);
        loop {
            match read_bounded_line_into(&mut reader, &mut buf, MAX_IPC_LINE_BYTES).await {
                Ok(BoundedLine::Line) => {
                    *lock(&last_rx) = Instant::now();
                    if let Ok(line) = std::str::from_utf8(&buf) {
                        dispatch_line(line, &events, &pending);
                    }
                    shrink_scratch_if_oversized(&mut buf);
                }
                Ok(BoundedLine::TooLong) => {
                    tracing::warn!(
                        limit_bytes = MAX_IPC_LINE_BYTES,
                        "mpv IPC: 受信行がサイズ上限を超過したため破棄して継続します"
                    );
                }
                Ok(BoundedLine::InvalidUtf8) => {
                    tracing::debug!("mpv IPC: UTF-8 として不正な行をスキップ");
                }
                Ok(BoundedLine::Eof) | Err(_) => break,
            }
        }
        // pending 解決と Disconnected 通知より先に切断確定を公開する
        disconnected.store(true, Ordering::Release);
        // 応答待ちのコマンドをすべて失敗させてから切断を通知する
        for (_, tx) in lock(&pending).drain() {
            let _ = tx.send(Err(IpcError::Closed));
        }
        let _ = events.send(IpcEvent::Disconnected).await;
    })
}

#[derive(Deserialize)]
struct PropertyChangeLine<'a> {
    request_id: Option<u64>,
    #[serde(borrow)]
    event: Option<Cow<'a, str>>,
    id: Option<u64>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    data: Option<IpcPropData>,
}

#[derive(Debug)]
pub enum DecodedIpcLine {
    /// コマンド応答（`request_id` 付き）。
    Response {
        request_id: u64,
        result: Result<Value, String>,
    },
    /// イベント通知（`property-change` ゼロコピー高速経路または一般イベント）。
    Event(IpcEvent),
    /// 解釈対象外（非オブジェクト JSON や `event`/`request_id` 不在）。
    Ignored,
    /// JSON として解釈不能な行。
    InvalidJson,
}

/// 本番 IPC リーダと同一のデコード経路（`PropertyChangeLine` 高速経路 + `Value` フォールバック）。
pub fn decode_ipc_line(line: &str) -> DecodedIpcLine {
    if line.contains("\"property-change\"") {
        if let Ok(msg) = serde_json::from_str::<PropertyChangeLine<'_>>(line) {
            if msg.request_id.is_none() && msg.event.as_deref() == Some("property-change") {
                return DecodedIpcLine::Event(IpcEvent::PropertyChange {
                    id: msg.id.unwrap_or(0),
                    name: msg.name.map(Cow::into_owned).unwrap_or_default(),
                    data: msg.data.unwrap_or(IpcPropData::Null),
                });
            }
        }
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return DecodedIpcLine::InvalidJson;
    };
    let Value::Object(mut map) = v else {
        return DecodedIpcLine::Ignored;
    };
    // コマンド応答は request_id を持つ
    if let Some(req_id) = map.get("request_id").and_then(Value::as_u64) {
        let result = match map.get("error").and_then(Value::as_str) {
            Some("success") | None => Ok(map.remove("data").unwrap_or(Value::Null)),
            Some(err) => Err(err.to_string()),
        };
        return DecodedIpcLine::Response {
            request_id: req_id,
            result,
        };
    }
    let ev = match map.get("event").and_then(Value::as_str) {
        Some("property-change") => IpcEvent::PropertyChange {
            id: map.get("id").and_then(Value::as_u64).unwrap_or(0),
            name: match map.remove("name") {
                Some(Value::String(s)) => s,
                _ => String::new(),
            },
            data: map
                .remove("data")
                .map(IpcPropData::from)
                .unwrap_or(IpcPropData::Null),
        },
        Some(name) => IpcEvent::Event {
            name: name.to_string(),
            data: Value::Object(map),
        },
        None => return DecodedIpcLine::Ignored,
    };
    DecodedIpcLine::Event(ev)
}

fn dispatch_line(line: &str, events: &mpsc::Sender<IpcEvent>, pending: &Arc<Mutex<PendingMap>>) {
    match decode_ipc_line(line) {
        DecodedIpcLine::InvalidJson => {
            tracing::debug!(line_len = line.len(), "mpv IPC: 解釈不能な行をスキップ");
        }
        DecodedIpcLine::Ignored => {}
        DecodedIpcLine::Response { request_id, result } => {
            if let Some(tx) = lock(pending).remove(&request_id) {
                let _ = tx.send(result.map_err(IpcError::Mpv));
            }
        }
        DecodedIpcLine::Event(ev) => {
            // try_send: 受信側が溢れていても読み取りを止めない（最新値で追いつく設計）
            if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) = events.try_send(ev) {
                tracing::warn!("mpv IPC イベントチャネルが満杯のためイベントを破棄");
            }
        }
    }
}

#[cfg(test)]
#[path = "ipc_tests.rs"]
mod tests;
