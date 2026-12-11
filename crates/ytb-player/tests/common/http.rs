use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// HTTP Range ヘッダを解釈し、ステータスとバイト範囲 `(start, end)` を返す。
pub fn range_response(header: &str, body_len: usize) -> (&'static str, usize, usize) {
    for line in header.lines() {
        let Some(value) = line
            .strip_prefix("Range:")
            .or_else(|| line.strip_prefix("range:"))
        else {
            continue;
        };
        let Some(range) = value.trim().strip_prefix("bytes=") else {
            continue;
        };
        let Some((start, end)) = range.split_once('-') else {
            continue;
        };
        let start = start.parse().unwrap_or(0);
        let end = if end.is_empty() {
            body_len.saturating_sub(1)
        } else {
            end.parse().unwrap_or_else(|_| body_len.saturating_sub(1))
        };
        return ("206 Partial Content", start, end);
    }
    ("200 OK", 0, body_len.saturating_sub(1))
}

fn read_http_request(stream: &mut TcpStream, timeout: Duration) -> String {
    // accept した socket が非ブロッキングのままだと read が即時失敗するため blocking へ戻す。
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(timeout));
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    while request.len() < 16_384 {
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
    String::from_utf8_lossy(&request).to_string()
}

fn drain_http_connection(stream: &mut TcpStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut chunk = [0_u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn write_range_response(
    stream: &mut TcpStream,
    header: &str,
    body: &[u8],
    content_type: Option<&str>,
    drain: bool,
) {
    let (status, start, end) = range_response(header, body.len());
    let end = end.min(body.len().saturating_sub(1));
    let part = if start < body.len() {
        &body[start..=end]
    } else {
        &[]
    };
    let mut response = Vec::new();
    let mut lines = vec![
        format!("HTTP/1.1 {status}"),
        format!("Content-Length: {}", part.len()),
    ];
    if let Some(content_type) = content_type {
        lines.push(format!("Content-Type: {content_type}"));
    }
    lines.push("Accept-Ranges: bytes".to_string());
    lines.push("Connection: close".to_string());
    for line in lines {
        response.extend_from_slice(line.as_bytes());
        response.extend_from_slice(b"\r\n");
    }
    if status.starts_with("206") {
        response.extend_from_slice(
            format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()).as_bytes(),
        );
    }
    response.extend_from_slice(b"\r\n");
    response.extend_from_slice(part);
    if stream.write_all(&response).is_ok() {
        if drain {
            drain_http_connection(stream);
        } else {
            let _ = stream.shutdown(Shutdown::Write);
        }
    }
}

/// 単一バイト列を Range 対応で配信し、受信リクエストを記録するローカル HTTP サーバ。
pub struct RangeHttpServer {
    pub url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RangeHttpServer {
    pub fn start(path: &str, body: Vec<u8>, content_type: Option<&'static str>) -> Self {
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
                    let body = body.clone();
                    let requests = Arc::clone(&requests);
                    std::thread::spawn(move || {
                        let header = read_http_request(&mut stream, Duration::from_millis(2_000));
                        requests
                            .lock()
                            .expect("http request log poisoned")
                            .push(header.clone());
                        write_range_response(&mut stream, &header, &body, content_type, true);
                    });
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}{path}"),
            requests,
            stop,
            join: Some(join),
        }
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("http request log poisoned")
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .expect("http request log poisoned")
            .len()
    }
}

impl Drop for RangeHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 複数ルートを Range 対応で配信するローカル静的 HTTP サーバ。
pub struct StaticHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl StaticHttpServer {
    pub fn start(routes: Vec<(String, Vec<u8>, &'static str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes = Arc::new(routes);
        let stop = Arc::new(AtomicBool::new(false));
        let join = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    let routes = Arc::clone(&routes);
                    std::thread::spawn(move || {
                        let header = read_http_request(&mut stream, Duration::from_millis(2_000));
                        let path = header
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let Some((_, body, content_type)) =
                            routes.iter().find(|(route, _, _)| route == path)
                        else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                            return;
                        };
                        write_range_response(&mut stream, &header, body, Some(content_type), false);
                    });
                }
            }
        });
        Self {
            port,
            stop,
            join: Some(join),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for StaticHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
