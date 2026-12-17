//! アプリ全体で共有する HTTP クライアント層（Phase 1A / Issue #237）。
//!
//! 3 層一方向依存ルールに従い、下位共有層 `util` に配置して上位層・ドメイン層へ一切依存しない。
//! 各ドメイン（`innertube`・`ytapi`・`feed`・`metaresolve`・`mpv`）での重複生成と TLS 初期化コストを避け、
//! コネクションプール・HTTP/2 多重化・gzip 圧縮を単一の共有基盤へ集約する。
//! 個別リクエストのタイムアウトは各呼び出し元の `RequestBuilder::timeout(...)` で指定する。

use std::time::Duration;

use thiserror::Error;

/// 通常通信用の接続確立タイムアウト。
const STANDARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Shorts 判定などリダイレクト非追跡用途の接続確立タイムアウト。
const NO_REDIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// アプリ全体で共有する `reqwest::Client` の組。
/// `reqwest::Client` は内部で `Arc` 共有されているため `Clone` は軽量。
#[derive(Clone)]
pub struct HttpClients {
    /// 通常通信用（InnerTube / YouTube Data API v3 / RSS / SponsorBlock）。
    pub standard: reqwest::Client,
    /// リダイレクト非追跡用（Shorts 判定: `/shorts/<id>` の 200 / 303 を直接判定する）。
    pub no_redirect: reqwest::Client,
}

/// `reqwest`（`rustls-no-provider`）用の既定暗号プロバイダ（`ring`）をプロセス内で 1 回登録する。
pub(crate) fn ensure_rustls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

impl HttpClients {
    /// 共有 HTTP クライアント群を構築する。
    /// TLS 初期化不能などの異常時は起動を失敗させるため `Result` を返す。
    pub fn new() -> Result<Self, reqwest::Error> {
        ensure_rustls_provider();
        let standard = reqwest::Client::builder()
            .connect_timeout(STANDARD_CONNECT_TIMEOUT)
            .build()?;
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(NO_REDIRECT_CONNECT_TIMEOUT)
            .build()?;
        Ok(Self {
            standard,
            no_redirect,
        })
    }
}

/// 共有 HTTP クライアントによる有界ボディ読取の失敗理由（CWE-400 対策）。
#[derive(Debug, Error)]
pub enum BoundedReadError {
    #[error("HTTP 応答の読み取りに失敗: {0}")]
    Http(reqwest::Error),
    #[error("HTTP 応答サイズが上限 ({limit} バイト) を超過: actual={actual:?}")]
    TooLarge { limit: usize, actual: Option<u64> },
}

/// `read_bounded_bytes` で `Content-Length` に応じて事前確保する初期容量の上限（512 KiB）。
/// `len > max_bytes` 先行拒否（CWE-400）の後段で適用し、応答一括受信時の再確保を抑える。
const MAX_INITIAL_READ_CAPACITY: usize = 512 * 1024;

/// `reqwest::Response` のボディを `max_bytes` 上限付きで読み取る（CWE-400 対策）。
///
/// 1. `Content-Length` ヘッダが存在し `max_bytes` を超過していれば即座に `TooLarge` を返す。
/// 2. チャンク単位で積算し、`max_bytes` を超えた時点で即座に打ち切る。
/// 3. `reqwest::Error` は `without_url()` で URL（API キー等）を除去して返す。
pub async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(BoundedReadError::TooLarge {
                limit: max_bytes,
                actual: Some(len),
            });
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map_or(0, |n| n.min(max_bytes).min(MAX_INITIAL_READ_CAPACITY));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| BoundedReadError::Http(e.without_url()))?
    {
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            return Err(BoundedReadError::TooLarge {
                limit: max_bytes,
                actual: Some(next_len as u64),
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// `reqwest::Response` のボディを `max_bytes` 上限付きでテキストとして読み取る（CWE-400 対策）。
pub async fn read_bounded_text(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, BoundedReadError> {
    let bytes = read_bounded_bytes(resp, max_bytes).await?;
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn http_clients_new_succeeds_and_is_cloneable() {
        let clients = HttpClients::new().expect("HttpClients::new should succeed");
        let _cloned = clients.clone();
    }

    #[tokio::test]
    async fn no_redirect_client_does_not_follow_303() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 303 See Other\r\nLocation: /watch?v=abc\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let clients = HttpClients::new().expect("HttpClients::new");
        let resp = clients
            .no_redirect
            .head(format!("http://{addr}/shorts/abc"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .expect("head request should succeed");
        assert_eq!(resp.status(), reqwest::StatusCode::SEE_OTHER);
        let _ = server.join();
    }

    #[tokio::test]
    async fn standard_client_sends_gzip_accept_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let mut req_text = String::new();
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                if let Ok(n) = stream.read(&mut buf) {
                    req_text = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
            req_text
        });

        let clients = HttpClients::new().expect("HttpClients::new");
        let resp = clients
            .standard
            .get(format!("http://{addr}/ping"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .expect("get request should succeed");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let req_text = server.join().expect("server thread");
        assert!(
            req_text.contains("accept-encoding:") && req_text.contains("gzip"),
            "expected Accept-Encoding: gzip header, got:\n{req_text}"
        );
    }

    #[tokio::test]
    async fn read_bounded_bytes_enforces_content_length_and_chunk_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            for idx in 0..3 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    match idx {
                        // 1) Content-Length が上限超過
                        0 => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                            );
                        }
                        // 2) Content-Length なし（chunked）で上限超過
                        1 => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\nabcdef\r\n6\r\nghijkl\r\n0\r\n\r\n",
                            );
                        }
                        // 3) 上限ちょうどは成功
                        _ => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
                            );
                        }
                    }
                }
            }
        });

        let clients = HttpClients::new().expect("HttpClients::new");
        let r0 = clients
            .standard
            .get(format!("http://{addr}/cl"))
            .send()
            .await
            .unwrap();
        assert!(matches!(
            read_bounded_bytes(r0, 10).await,
            Err(BoundedReadError::TooLarge {
                limit: 10,
                actual: Some(100)
            })
        ));

        let r1 = clients
            .standard
            .get(format!("http://{addr}/chunk"))
            .send()
            .await
            .unwrap();
        assert!(matches!(
            read_bounded_bytes(r1, 10).await,
            Err(BoundedReadError::TooLarge {
                limit: 10,
                actual: Some(12)
            })
        ));

        let r2 = clients
            .standard
            .get(format!("http://{addr}/ok"))
            .send()
            .await
            .unwrap();
        assert_eq!(read_bounded_bytes(r2, 10).await.unwrap(), b"0123456789");

        let _ = server.join();
    }

    #[tokio::test]
    async fn read_bounded_text_preserves_valid_utf8_and_replaces_invalid_utf8() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            for idx in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let body: &[u8] = if idx == 0 {
                        "正常UTF8".as_bytes()
                    } else {
                        b"ab\xffcd"
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                }
            }
        });

        let clients = HttpClients::new().expect("HttpClients::new");
        let r0 = clients
            .standard
            .get(format!("http://{addr}/valid"))
            .send()
            .await
            .unwrap();
        assert_eq!(read_bounded_text(r0, 64).await.unwrap(), "正常UTF8");

        let r1 = clients
            .standard
            .get(format!("http://{addr}/invalid"))
            .send()
            .await
            .unwrap();
        assert_eq!(read_bounded_text(r1, 64).await.unwrap(), "ab\u{FFFD}cd");

        let _ = server.join();
    }

    #[tokio::test]
    async fn read_bounded_bytes_handles_mid_size_body_and_still_rejects_oversized_content_length() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");
        let payload = vec![b'x'; 128 * 1024];
        let payload_srv = payload.clone();
        let server = thread::spawn(move || {
            for idx in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    if idx == 0 {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_srv.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&payload_srv);
                    } else {
                        // 512 KiB 初期容量上限より大きく、かつ max_bytes 超過の Content-Length を先行拒否
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2097152\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            }
        });

        let clients = HttpClients::new().expect("HttpClients::new");
        let r0 = clients
            .standard
            .get(format!("http://{addr}/mid"))
            .send()
            .await
            .unwrap();
        let got = read_bounded_bytes(r0, 1024 * 1024).await.unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, payload);

        let r1 = clients
            .standard
            .get(format!("http://{addr}/huge"))
            .send()
            .await
            .unwrap();
        assert!(matches!(
            read_bounded_bytes(r1, 1024 * 1024).await,
            Err(BoundedReadError::TooLarge {
                limit: 1_048_576,
                actual: Some(2_097_152)
            })
        ));

        let _ = server.join();
    }
}
