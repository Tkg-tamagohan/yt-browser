//! `deps::managed` の単体テスト・ローカルモック HTTP 統合テスト（Issue #513）。

use super::*;
use crate::db::Db;
use crate::yt::{ResolvedDeno, YtDlpResolver, SETTING_DENO_PATH, SETTING_YTDLP_PATH};
use std::io::Cursor;
use std::net::TcpListener;
use std::sync::Mutex as StdMutex;
use std::thread::JoinHandle;
use std::time::Instant;

// ---------------------------------------------------------------------------
// テスト補助
// ---------------------------------------------------------------------------

/// モック HTTP サーバーの 1 応答。
enum Mock {
    /// 200 + Content-Length 付き本文。
    Ok(Vec<u8>),
    /// リダイレクト。
    Redirect(u16, String),
    /// Content-Length を宣言しつつ本文を途中で切断する（通信中断）。
    Truncated { declared: usize, body: Vec<u8> },
    /// Content-Length なしの chunked 本文。
    Chunked(Vec<u8>),
}

fn render(resp: &Mock) -> Vec<u8> {
    match resp {
        Mock::Ok(body) => {
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(body);
            out
        }
        Mock::Redirect(code, loc) => format!(
            "HTTP/1.1 {code} Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes(),
        Mock::Truncated { declared, body } => {
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();
            out.extend_from_slice(body);
            out
        }
        Mock::Chunked(body) => {
            let mut out =
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
            for chunk in body.chunks(4096) {
                out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                out.extend_from_slice(chunk);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"0\r\n\r\n");
            out
        }
    }
}

/// 応答列を順に返すローカルモック HTTP サーバーを起動する。
/// 戻り値のスレッドは受信したリクエストパスを順に返す（10 秒以内に接続が無ければ打ち切る）。
fn spawn_mock(responses: Vec<Mock>) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let mut paths = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        for resp in responses {
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break Some(s),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            break None;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break None,
                }
            };
            let Some(stream) = stream.as_mut() else {
                break;
            };
            stream.set_nonblocking(false).unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 2048];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&req);
            let path = text
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("")
                .to_string();
            paths.push(path);
            let _ = stream.write_all(&render(&resp));
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        paths
    });
    (port, handle)
}

fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn test_asset(tool: ManagedTool, port: u16) -> ReleaseAsset {
    release_asset_with_base(tool, &format!("http://127.0.0.1:{port}/dl/")).unwrap()
}

fn test_limits() -> FetchLimits {
    FetchLimits {
        max_redirects: 3,
        checksum_timeout: Duration::from_secs(5),
        binary_timeout: Duration::from_secs(10),
    }
}

/// イベントを記録するコールバック。
fn recorder() -> (
    Arc<StdMutex<Vec<ManagedInstallEvent>>>,
    impl Fn(ManagedInstallEvent) + Send + Sync,
) {
    let events = Arc::new(StdMutex::new(Vec::new()));
    let sink = events.clone();
    (events, move |e| sink.lock().unwrap().push(e))
}

/// 管理ディレクトリに残っている一時ファイル名の一覧。
fn temp_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with(TEMP_FILE_PREFIX))
                .collect()
        })
        .unwrap_or_default()
}

async fn run_install(
    tool: ManagedTool,
    asset: &ReleaseAsset,
    dir: &Path,
    port: u16,
    on_event: &(dyn Fn(ManagedInstallEvent) + Send + Sync),
    cancel: &InstallCancel,
) -> Result<PathBuf, ManagedInstallError> {
    let http = HttpClients::new().unwrap();
    let result = install_with_config(
        &http,
        tool,
        asset,
        dir,
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        test_limits(),
        on_event,
        cancel,
    )
    .await;
    report_result(tool, result, on_event)
}

fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn deno_entry() -> String {
    executable_file_name(DENO_PROGRAM)
}

/// ZIP を一時ファイルへ書き出し、`extract_single_entry` の結果と展開先の残存有無を返す。
fn extract_bytes(zip_bytes: &[u8], max: u64) -> (Result<(), ManagedInstallError>, bool, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("a.zip");
    std::fs::write(&zip_path, zip_bytes).unwrap();
    let out = dir.path().join("out.part");
    let res = extract_single_entry(
        &zip_path,
        &deno_entry(),
        &out,
        max,
        &RunCancel::from_external(&InstallCancel::new()),
    )
    .map(|mut guard| guard.disarm());
    let exists = out.exists();
    let content = std::fs::read(&out).unwrap_or_default();
    (res, exists, content)
}

// ---------------------------------------------------------------------------
// URL 検証・リダイレクト
// ---------------------------------------------------------------------------

/// DB-MI-01: 本番 URL 検証ポリシー。ツールごとの公式 GitHub Releases パスと公式 CDN だけを許可し、
/// HTTP・認証情報・明示ポート・許可外ホスト・他リポジトリ・トラバーサルを拒否する。
#[test]
fn validate_url_production_policy_allows_only_official_release_hosts() {
    let ytdlp = UrlPolicy::Production {
        github_prefix: YTDLP_RELEASES_PREFIX,
    };
    let deno = UrlPolicy::Production {
        github_prefix: DENO_RELEASES_PREFIX,
    };
    for ok in [
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        "https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.01/SHA2-256SUMS",
        "https://release-assets.githubusercontent.com/github-production-release-asset/1/2?sig=x",
        "https://objects.githubusercontent.com/github-production-release-asset-2e65be/3",
        "https://github-releases.githubusercontent.com/4/5",
    ] {
        assert!(validate_url(ok, ytdlp).is_ok(), "{ok}");
    }
    assert!(validate_url(
        "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip",
        deno
    )
    .is_ok());

    for bad in [
        // HTTP スキーム
        "http://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        // 認証情報
        "https://user:pass@github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        "https://token@objects.githubusercontent.com/asset",
        // 明示ポート（非標準・明示 443）
        "https://github.com:8443/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        "https://github.com:443/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        "https://objects.githubusercontent.com:443/asset",
        // 許可外ホスト・他リポジトリ・他ツールのリリース
        "https://evil.example.com/yt-dlp.exe",
        "https://github.com/other/yt-dlp/releases/latest/download/yt-dlp.exe",
        "https://github.com/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
        "https://github.com/denoland/deno/releases/latest/download/deno.zip",
        "https://raw.githubusercontent.com/yt-dlp/yt-dlp/master/yt-dlp.exe",
        // トラバーサル
        "https://github.com/yt-dlp/yt-dlp/releases/../../evil/x.exe",
        "https://github.com/yt-dlp/yt-dlp/releases/%2e%2e/x.exe",
        // 空
        "",
    ] {
        assert!(
            matches!(
                validate_url(bad, ytdlp),
                Err(ManagedInstallError::DisallowedUrl(_))
            ),
            "{bad}"
        );
    }
    // deno ポリシーは yt-dlp のリリースパスを許可しない
    assert!(validate_url(
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        deno
    )
    .is_err());
}

/// DB-MI-02: 本番のアセット定義は公式 latest リリースの URL を指し、本番ポリシーを満たす。
#[test]
fn production_release_urls_pass_production_policy() {
    for tool in [ManagedTool::YtDlp, ManagedTool::Deno] {
        let Ok((asset, policy)) = production_release(tool) else {
            continue; // 管理導入対象外の OS・CPU
        };
        assert!(validate_url(&asset.binary_url, policy).is_ok());
        assert!(validate_url(&asset.checksum_url, policy).is_ok());
    }
    if cfg!(all(windows, target_arch = "x86_64")) {
        let (y, _) = production_release(ManagedTool::YtDlp).unwrap();
        assert_eq!(
            y.binary_url,
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
        );
        assert_eq!(
            y.checksum_url,
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS"
        );
        assert_eq!(y.payload, Payload::Raw);
        let (d, _) = production_release(ManagedTool::Deno).unwrap();
        assert_eq!(
            d.binary_url,
            "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip"
        );
        assert_eq!(
            d.checksum_url,
            "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip.sha256sum"
        );
        assert_eq!(
            d.payload,
            Payload::Zip {
                entry: "deno.exe".to_string()
            }
        );
    }
}

/// DB-MI-03: 手動リダイレクト追跡。相対リダイレクトの正常追跡、許可外ホスト・別ポートへの
/// リダイレクト拒否、ホップ上限超過拒否、Location 欠落拒否、エラー応答拒否。
#[tokio::test]
async fn manual_redirects_follow_relative_and_reject_disallowed_targets() {
    let http = HttpClients::new().unwrap();
    let fetch = |port: u16, max: usize| {
        let http = http.clone();
        async move {
            fetch_with_manual_redirects(
                &http,
                &format!("http://127.0.0.1:{port}/start"),
                UrlPolicy::LoopbackTestOnly { allowed_port: port },
                max,
                Duration::from_secs(5),
                1024,
                &RunCancel::from_external(&InstallCancel::new()),
            )
            .await
        }
    };

    // (a) 相対リダイレクトを 2 回追跡して 200 に到達
    let (port, srv) = spawn_mock(vec![
        Mock::Redirect(302, "/hop1".into()),
        Mock::Redirect(307, "/final".into()),
        Mock::Ok(b"ok".to_vec()),
    ]);
    let resp = fetch(port, 3).await.unwrap();
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"ok");
    assert_eq!(srv.join().unwrap(), vec!["/start", "/hop1", "/final"]);

    // (b) 許可外ホストへのリダイレクト
    let (port, srv) = spawn_mock(vec![Mock::Redirect(
        302,
        "https://evil.example.com/yt-dlp.exe".into(),
    )]);
    assert!(matches!(
        fetch(port, 3).await,
        Err(ManagedInstallError::DisallowedUrl(_))
    ));
    let _ = srv.join();

    // (c) 別ポート・認証情報付きへのリダイレクト
    let (port, srv) = spawn_mock(vec![Mock::Redirect(302, "http://127.0.0.1:1/x".into())]);
    assert!(matches!(
        fetch(port, 3).await,
        Err(ManagedInstallError::DisallowedUrl(_))
    ));
    let _ = srv.join();
    let (port, srv) = spawn_mock(vec![Mock::Redirect(
        302,
        "http://user:pw@127.0.0.1:1/x".into(),
    )]);
    assert!(matches!(
        fetch(port, 3).await,
        Err(ManagedInstallError::DisallowedUrl(_))
    ));
    let _ = srv.join();

    // (d) ホップ上限超過（上限 2 で 3 回リダイレクト）
    let (port, srv) = spawn_mock(vec![
        Mock::Redirect(302, "/h1".into()),
        Mock::Redirect(302, "/h2".into()),
        Mock::Redirect(302, "/h3".into()),
    ]);
    assert!(matches!(
        fetch(port, 2).await,
        Err(ManagedInstallError::TooManyRedirects(2))
    ));
    let _ = srv.join();

    // (e) Content-Length 上限超過は本文を読む前に拒否
    let (port, srv) = spawn_mock(vec![Mock::Ok(vec![b'x'; 2048])]);
    assert!(matches!(
        fetch(port, 3).await,
        Err(ManagedInstallError::ResponseTooLarge { limit: 1024 })
    ));
    let _ = srv.join();
}

// ---------------------------------------------------------------------------
// チェックサム解析
// ---------------------------------------------------------------------------

/// DB-MI-04: yt-dlp `SHA2-256SUMS` の厳格解析。対象行の抽出（大文字 16 進も受理）、
/// 欠落・重複・未知形式行・桁数不正・非 16 進の拒否。
#[test]
fn parse_sha256sums_is_strict() {
    let a = "64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf";
    let b = "4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6";
    let body = format!("{a}  yt-dlp\n{b}  yt-dlp.exe\n{a}  yt-dlp_x86.exe\n");
    let got = parse_sha256sums(body.as_bytes(), "yt-dlp.exe").unwrap();
    assert_eq!(decode_sha256_hex(b).unwrap(), got);
    // 完全一致のみ（`yt-dlp` は `yt-dlp.exe` と区別する）
    assert_eq!(
        parse_sha256sums(body.as_bytes(), "yt-dlp").unwrap(),
        decode_sha256_hex(a).unwrap()
    );
    // 大文字・CRLF・バイナリモード `*` を受理
    let upper = format!("{} *yt-dlp.exe\r\n", b.to_ascii_uppercase());
    assert_eq!(
        parse_sha256sums(upper.as_bytes(), "yt-dlp.exe").unwrap(),
        got
    );

    // 欠落
    assert!(matches!(
        parse_sha256sums(format!("{a}  yt-dlp\n").as_bytes(), "yt-dlp.exe"),
        Err(ManagedInstallError::ChecksumMissing(_))
    ));
    // 重複（同値でも拒否）
    assert!(matches!(
        parse_sha256sums(
            format!("{b}  yt-dlp.exe\n{a}  yt-dlp.exe\n").as_bytes(),
            "yt-dlp.exe"
        ),
        Err(ManagedInstallError::InvalidChecksum(_))
    ));
    for bad in [
        format!("{b} yt-dlp.exe\n"),                // 区切りが空白 1 個
        format!("{}  yt-dlp.exe\n", &b[..63]),      // 63 桁
        format!("{}g  yt-dlp.exe\n", &b[..63]),     // 非 16 進
        format!("SHA256 (yt-dlp.exe) = {b}\n"),     // BSD 形式は未対応
        format!("{b}  yt-dlp.exe\ngarbage line\n"), // 解析不能な行の混入
        format!("{b}  yt-dlp.exe \n"),              // 末尾空白付きファイル名
    ] {
        assert!(
            matches!(
                parse_sha256sums(bad.as_bytes(), "yt-dlp.exe"),
                Err(ManagedInstallError::InvalidChecksum(_))
            ),
            "{bad:?}"
        );
    }
    // 非 UTF-8
    assert!(parse_sha256sums(&[0xff, 0x00, 0x41], "yt-dlp.exe").is_err());
}

/// DB-MI-05: deno `<asset>.sha256sum` の厳格解析。公式 Windows 版の Get-FileHash 一覧形式
/// （先頭空行・CRLF・大文字）と sha256sum 1 行形式を受理し、アルゴリズム違い・ファイル名不一致・
/// 項目欠落・未知項目・重複・複数行の sha256sum を拒否する。
#[test]
fn parse_single_asset_checksum_accepts_official_formats_only() {
    let asset = "deno-x86_64-pc-windows-msvc.zip";
    let hex = "EFDEB5D780FABA02B4AF2DDDAAAE6B360C188F97F0E43774DF56E0240B7AEADE";
    let expected = decode_sha256_hex(hex).unwrap();
    let official = format!(
        "\r\nAlgorithm : SHA256\r\nHash      : {hex}\r\nPath      : C:\\a\\deno\\deno\\target\\release\\{asset}\r\n\r\n\r\n"
    );
    assert_eq!(
        parse_single_asset_checksum(official.as_bytes(), asset).unwrap(),
        expected
    );
    // UTF-8 BOM・UTF-16LE BOM 付きでも同じ結果
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(official.as_bytes());
    assert_eq!(parse_single_asset_checksum(&bom, asset).unwrap(), expected);
    let mut utf16 = vec![0xFF, 0xFE];
    for u in official.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(
        parse_single_asset_checksum(&utf16, asset).unwrap(),
        expected
    );
    // sha256sum 1 行形式（非 Windows 版）
    let linux = format!(
        "{}  deno-x86_64-unknown-linux-gnu.zip\n",
        hex.to_ascii_lowercase()
    );
    assert_eq!(
        parse_single_asset_checksum(linux.as_bytes(), "deno-x86_64-unknown-linux-gnu.zip").unwrap(),
        expected
    );

    let reject = |body: String| parse_single_asset_checksum(body.as_bytes(), asset);
    assert!(matches!(
        reject(format!(
            "Algorithm : SHA1\nHash : {hex}\nPath : C:\\x\\{asset}\n"
        )),
        Err(ManagedInstallError::InvalidChecksum(_))
    ));
    assert!(matches!(
        reject(format!(
            "Algorithm : SHA256\nHash : {hex}\nPath : C:\\x\\deno-other.zip\n"
        )),
        Err(ManagedInstallError::ChecksumMissing(_))
    ));
    assert!(matches!(
        reject(format!("Algorithm : SHA256\nHash : {hex}\n")),
        Err(ManagedInstallError::InvalidChecksum(_))
    ));
    assert!(matches!(
        reject(format!(
            "Algorithm : SHA256\nHash : {hex}\nPath : C:\\x\\{asset}\nExtra : 1\n"
        )),
        Err(ManagedInstallError::InvalidChecksum(_))
    ));
    assert!(matches!(
        reject(format!(
            "Algorithm : SHA256\nHash : {hex}\nHash : {hex}\nPath : C:\\x\\{asset}\n"
        )),
        Err(ManagedInstallError::InvalidChecksum(_))
    ));
    assert!(matches!(
        reject(format!(
            "Algorithm : SHA256\nHash : {}\nPath : C:\\x\\{asset}\n",
            &hex[..60]
        )),
        Err(ManagedInstallError::InvalidChecksum(_))
    ));
    assert!(reject(format!("{hex}  {asset}\n{hex}  {asset}\n")).is_err());
    assert!(matches!(
        reject(format!("{hex}  deno-other.zip\n")),
        Err(ManagedInstallError::ChecksumMissing(_))
    ));
    assert!(reject(String::new()).is_err());
}

// ---------------------------------------------------------------------------
// ZIP 展開
// ---------------------------------------------------------------------------

/// DB-MI-06: deno ZIP 展開。単一の対象エントリは展開し、Zip Slip（`../`・絶対パス・ドライブ指定・
/// バックスラッシュ）・余分なエントリ・ディレクトリ・シンボリックリンク・対象欠落・展開サイズ上限超過を拒否し、
/// 拒否時は展開先を残さない。
#[test]
fn extract_single_entry_rejects_zip_slip_extra_missing_and_oversize() {
    let entry = deno_entry();
    // 正常
    let (res, exists, content) = extract_bytes(&make_zip(&[(&entry, b"deno-binary")]), 1024);
    res.unwrap();
    assert!(exists);
    assert_eq!(content, b"deno-binary");

    // Zip Slip 系
    for name in [
        format!("../{entry}"),
        format!("/abs/{entry}"),
        format!("C:/x/{entry}"),
        format!("..\\{entry}"),
        format!("sub/../../{entry}"),
        format!("./{entry}"),
    ] {
        let (res, exists, _) = extract_bytes(&make_zip(&[(&name, b"x")]), 1024);
        assert!(
            matches!(res, Err(ManagedInstallError::UnsafeArchiveEntry(_))),
            "{name}: {res:?}"
        );
        assert!(!exists, "{name}");
    }

    // 余分なエントリ（対象の前後どちらでも拒否）・サブディレクトリ内の同名ファイル
    let nested = format!("sub/{entry}");
    for entries in [
        vec![(entry.as_str(), &b"a"[..]), ("README.md", &b"b"[..])],
        vec![("LICENSE", &b"b"[..]), (entry.as_str(), &b"a"[..])],
        vec![(nested.as_str(), &b"a"[..])],
    ] {
        let (res, exists, _) = extract_bytes(&make_zip(&entries), 1024);
        assert!(
            matches!(res, Err(ManagedInstallError::UnexpectedArchiveEntry(_))),
            "{res:?}"
        );
        assert!(!exists);
    }

    // ディレクトリ・シンボリックリンク
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.add_directory("sub/", options).unwrap();
    zip.start_file(entry.as_str(), options).unwrap();
    zip.write_all(b"a").unwrap();
    let (res, _, _) = extract_bytes(&zip.finish().unwrap().into_inner(), 1024);
    assert!(matches!(
        res,
        Err(ManagedInstallError::UnexpectedArchiveEntry(_))
    ));
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_symlink(entry.as_str(), "/etc/passwd", options)
        .unwrap();
    let (res, exists, _) = extract_bytes(&zip.finish().unwrap().into_inner(), 1024);
    assert!(matches!(
        res,
        Err(ManagedInstallError::UnexpectedArchiveEntry(_))
    ));
    assert!(!exists);

    // 対象欠落（空 ZIP）・ZIP として不正
    let (res, _, _) = extract_bytes(&make_zip(&[]), 1024);
    assert!(matches!(
        res,
        Err(ManagedInstallError::MissingArchiveEntry(_))
    ));
    let (res, _, _) = extract_bytes(b"not a zip", 1024);
    assert!(matches!(res, Err(ManagedInstallError::InvalidArchive(_))));

    // 展開サイズ上限超過（宣言サイズで拒否）
    let big = vec![b'z'; 4096];
    let (res, exists, _) = extract_bytes(&make_zip(&[(&entry, &big)]), 1024);
    assert!(matches!(
        res,
        Err(ManagedInstallError::ExtractedTooLarge { limit: 1024 })
    ));
    assert!(!exists);
    // 上限ちょうどは受理
    let (res, _, content) = extract_bytes(&make_zip(&[(&entry, &big)]), 4096);
    res.unwrap();
    assert_eq!(content.len(), 4096);
}

/// DB-MI-07: 展開中のキャンセルは展開先を残さず `Cancelled` を返す。
#[test]
fn extract_single_entry_honors_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("a.zip");
    std::fs::write(&zip_path, make_zip(&[(&deno_entry(), &[1u8; 1024][..])])).unwrap();
    let out = dir.path().join("out.part");
    let cancel = InstallCancel::new();
    cancel.cancel();
    let res = extract_single_entry(
        &zip_path,
        &deno_entry(),
        &out,
        4096,
        &RunCancel::from_external(&cancel),
    );
    assert!(matches!(res, Err(ManagedInstallError::Cancelled)));
    assert!(!out.exists());
}

// ---------------------------------------------------------------------------
// 導入フロー（ローカルモック HTTP）
// ---------------------------------------------------------------------------

/// DB-MI-08: yt-dlp の正常導入（リダイレクト経由）とアトミック配置、進捗イベント列、
/// および `YtDlpResolver` の解決順（`ytdlp.path` > 同梱 > 管理下 > PATH）と `collect_deps_status` での検出。
#[tokio::test]
async fn install_ytdlp_success_and_resolver_priority() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let payload = b"fake yt-dlp binary v2".to_vec();
    let placeholder = "0".repeat(64);
    let (port, srv) = {
        let asset_name = ytdlp_asset_name().unwrap().to_string();
        let sums = format!(
            "{placeholder}  yt-dlp_linux.zip\n{}  {asset_name}\n",
            sha256_hex(&payload)
        );
        spawn_mock(vec![
            Mock::Ok(sums.into_bytes()),
            Mock::Redirect(302, "/cdn/asset".into()),
            Mock::Ok(payload.clone()),
        ])
    };
    let asset = test_asset(ManagedTool::YtDlp, port);
    let (events, sink) = recorder();
    // 既存の旧版を置き換える
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(ManagedTool::YtDlp.installed_path(&bin), b"old").unwrap();

    let installed = run_install(
        ManagedTool::YtDlp,
        &asset,
        &bin,
        port,
        &sink,
        &InstallCancel::new(),
    )
    .await
    .unwrap();
    let paths = srv.join().unwrap();
    assert_eq!(paths[0], "/dl/SHA2-256SUMS");
    assert_eq!(paths[1], format!("/dl/{}", asset.asset_name));
    assert_eq!(paths[2], "/cdn/asset");
    assert_eq!(installed, ManagedTool::YtDlp.installed_path(&bin));
    assert_eq!(std::fs::read(&installed).unwrap(), payload);
    assert!(temp_files(&bin).is_empty(), "{:?}", temp_files(&bin));

    let events = events.lock().unwrap().clone();
    let phases: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ManagedInstallEvent::Phase { phase, .. } => Some(*phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        vec![
            ManagedInstallPhase::FetchingChecksum,
            ManagedInstallPhase::Downloading,
            ManagedInstallPhase::Verifying,
            ManagedInstallPhase::Installing,
        ]
    );
    assert!(events.contains(&ManagedInstallEvent::Progress {
        tool: ManagedTool::YtDlp,
        downloaded: payload.len() as u64,
        total: Some(payload.len() as u64),
    }));
    assert_eq!(
        events.last(),
        Some(&ManagedInstallEvent::Completed {
            tool: ManagedTool::YtDlp,
            path: installed.clone(),
        })
    );

    // 解決順: 管理下 > PATH（管理ディレクトリ指定時は PATH 上の yt-dlp より優先）
    let db = Db::connect_in_memory().unwrap();
    let managed_resolver = YtDlpResolver::new(None).with_managed_bin_dir(Some(bin.clone()));
    let installed_str = installed.to_string_lossy().into_owned();
    assert_eq!(
        managed_resolver.resolve_sync(&db),
        Some(installed_str.clone())
    );
    assert_eq!(managed_resolver.managed_bin_dir(), Some(bin.as_path()));
    // 管理ディレクトリ未指定（従来の `new`）では管理下を見ない
    assert_ne!(
        YtDlpResolver::new(None).resolve_sync(&db),
        Some(installed_str.clone())
    );
    // 同梱 > 管理下
    let res_dir = dir.path().join("resources");
    std::fs::create_dir_all(&res_dir).unwrap();
    let bundled = res_dir.join(executable_file_name(YTDLP_PROGRAM));
    std::fs::write(&bundled, b"bundled").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bundled, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let full = YtDlpResolver::new(Some(res_dir)).with_managed_bin_dir(Some(bin.clone()));
    assert_eq!(
        full.resolve_sync(&db),
        Some(bundled.to_string_lossy().into_owned())
    );
    // ytdlp.path > 同梱
    db.setting_set(SETTING_YTDLP_PATH, "/custom/yt-dlp")
        .unwrap();
    assert_eq!(full.resolve_sync(&db).as_deref(), Some("/custom/yt-dlp"));

    // collect_deps_status は管理下 yt-dlp を検出行として返す
    db.setting_set(SETTING_YTDLP_PATH, "").unwrap();
    let deps = crate::deps::collect_deps_status(&db, &managed_resolver).await;
    assert_eq!(deps[1].name, "yt-dlp");
    assert!(deps[1].detected);
    assert_eq!(deps[1].path.as_deref(), Some(installed_str.as_str()));
}

/// DB-MI-09: SHA-256 不一致時は一時ファイルを即削除して配置を拒否し、既存の配置ファイルを保持する。
#[tokio::test]
async fn install_rejects_checksum_mismatch_and_keeps_existing() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let dest = ManagedTool::YtDlp.installed_path(&bin);
    std::fs::write(&dest, b"old").unwrap();
    let asset_name = ytdlp_asset_name().unwrap();
    let sums = format!("{}  {asset_name}\n", sha256_hex(b"expected content"));
    let (port, srv) = spawn_mock(vec![
        Mock::Ok(sums.into_bytes()),
        Mock::Ok(b"tampered content".to_vec()),
    ]);
    let asset = test_asset(ManagedTool::YtDlp, port);
    let (events, sink) = recorder();
    let err = run_install(
        ManagedTool::YtDlp,
        &asset,
        &bin,
        port,
        &sink,
        &InstallCancel::new(),
    )
    .await
    .unwrap_err();
    let _ = srv.join();
    assert!(
        matches!(err, ManagedInstallError::ChecksumMismatch { .. }),
        "{err:?}"
    );
    assert!(temp_files(&bin).is_empty(), "{:?}", temp_files(&bin));
    assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    assert!(matches!(
        events.lock().unwrap().last(),
        Some(ManagedInstallEvent::Failed { .. })
    ));
}

/// DB-MI-10: 通信中断（Content-Length より短い本文）・サイズ上限超過（Content-Length・chunked）・
/// チェックサム欠落・エラー応答のいずれでも一時ファイルを残さず配置しない。
#[tokio::test]
async fn install_cleans_up_on_truncation_oversize_and_missing_checksum() {
    let asset_name = ytdlp_asset_name().unwrap();
    let payload = vec![b'p'; 2048];
    let good_sums = format!("{}  {asset_name}\n", sha256_hex(&payload)).into_bytes();
    let cases: Vec<(Vec<Mock>, u64, &str)> = vec![
        (
            vec![
                Mock::Ok(good_sums.clone()),
                Mock::Truncated {
                    declared: 4096,
                    body: payload.clone(),
                },
            ],
            MAX_YTDLP_BYTES,
            "truncated",
        ),
        (
            vec![Mock::Ok(good_sums.clone()), Mock::Ok(payload.clone())],
            1024,
            "content-length",
        ),
        (
            vec![Mock::Ok(good_sums.clone()), Mock::Chunked(payload.clone())],
            1024,
            "chunked",
        ),
        (
            vec![Mock::Ok(b"0000  other\n".to_vec())],
            MAX_YTDLP_BYTES,
            "bad-checksum",
        ),
        (
            vec![Mock::Ok(
                format!("{}  other.exe\n", sha256_hex(&payload)).into_bytes(),
            )],
            MAX_YTDLP_BYTES,
            "missing-checksum",
        ),
        (
            vec![
                Mock::Ok(good_sums.clone()),
                Mock::Redirect(302, "https://evil.example.com/x".into()),
            ],
            MAX_YTDLP_BYTES,
            "redirect-disallowed",
        ),
    ];
    for (mocks, max, label) in cases {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let (port, srv) = spawn_mock(mocks);
        let mut asset = test_asset(ManagedTool::YtDlp, port);
        asset.max_download_bytes = max;
        let (_events, sink) = recorder();
        let err = run_install(
            ManagedTool::YtDlp,
            &asset,
            &bin,
            port,
            &sink,
            &InstallCancel::new(),
        )
        .await
        .unwrap_err();
        let _ = srv.join();
        match label {
            "truncated" => assert!(
                matches!(err, ManagedInstallError::Http(_)),
                "{label}: {err:?}"
            ),
            "content-length" | "chunked" => assert!(
                matches!(err, ManagedInstallError::ResponseTooLarge { limit: 1024 }),
                "{label}: {err:?}"
            ),
            "bad-checksum" => assert!(
                matches!(err, ManagedInstallError::InvalidChecksum(_)),
                "{label}: {err:?}"
            ),
            "missing-checksum" => assert!(
                matches!(err, ManagedInstallError::ChecksumMissing(_)),
                "{label}: {err:?}"
            ),
            _ => assert!(
                matches!(err, ManagedInstallError::DisallowedUrl(_)),
                "{label}: {err:?}"
            ),
        }
        assert!(
            temp_files(&bin).is_empty(),
            "{label}: {:?}",
            temp_files(&bin)
        );
        assert!(!ManagedTool::YtDlp.installed_path(&bin).exists(), "{label}");
    }
}

/// DB-MI-11: 取得中のキャンセルは一時ファイルを削除して `Cancelled` を返し、
/// 同一配置先への同時導入は通信前に `AlreadyInProgress` で拒否する。
#[tokio::test]
async fn install_cancel_and_concurrent_guard() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let asset_name = ytdlp_asset_name().unwrap();
    let payload = vec![b'c'; 64 * 1024];
    let sums = format!("{}  {asset_name}\n", sha256_hex(&payload));
    let (port, srv) = spawn_mock(vec![Mock::Ok(sums.into_bytes()), Mock::Chunked(payload)]);
    let asset = test_asset(ManagedTool::YtDlp, port);
    let cancel = InstallCancel::new();
    let cancel_in_cb = cancel.clone();
    let on_event = move |e: ManagedInstallEvent| {
        if matches!(e, ManagedInstallEvent::Progress { .. }) {
            cancel_in_cb.cancel();
        }
    };
    let err = run_install(ManagedTool::YtDlp, &asset, &bin, port, &on_event, &cancel)
        .await
        .unwrap_err();
    let _ = srv.join();
    assert!(matches!(err, ManagedInstallError::Cancelled), "{err:?}");
    assert!(temp_files(&bin).is_empty(), "{:?}", temp_files(&bin));
    assert!(!ManagedTool::YtDlp.installed_path(&bin).exists());

    // 同一配置先の同時導入
    let _held = InProgressGuard::acquire(&ManagedTool::YtDlp.installed_path(&bin)).unwrap();
    let asset = test_asset(ManagedTool::YtDlp, 9);
    let (_events, sink) = recorder();
    let err = run_install(
        ManagedTool::YtDlp,
        &asset,
        &bin,
        9,
        &sink,
        &InstallCancel::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, ManagedInstallError::AlreadyInProgress(_)),
        "{err:?}"
    );
    drop(_held);
    assert!(InProgressGuard::acquire(&ManagedTool::YtDlp.installed_path(&bin)).is_ok());

    // 開始前キャンセル
    let cancelled = InstallCancel::new();
    cancelled.cancel();
    let err = run_install(ManagedTool::YtDlp, &asset, &bin, 9, &sink, &cancelled)
        .await
        .unwrap_err();
    assert!(matches!(err, ManagedInstallError::Cancelled));
}

/// DB-MI-12: deno の正常導入（Get-FileHash 形式チェックサム + ZIP 展開）と、
/// `YtDlpResolver` の deno 解決（`deno.path` > 管理下）・`--js-runtimes` 明示伝達・`collect_deps_status` の deno 行。
#[tokio::test]
async fn install_deno_success_and_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin with space,comma");
    let deno_body: &[u8] = if cfg!(unix) {
        b"#!/bin/sh\necho 'deno 9.9.9 (stable, release, test)'\n"
    } else {
        b"fake deno binary"
    };
    let zip_bytes = make_zip(&[(&deno_entry(), deno_body)]);
    let asset_name = deno_asset_name().unwrap();
    let checksum = format!(
        "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\deno\\deno\\target\\release\\{asset_name}\r\n\r\n",
        sha256_hex(&zip_bytes).to_ascii_uppercase()
    );
    let (port, srv) = spawn_mock(vec![
        Mock::Ok(checksum.into_bytes()),
        Mock::Ok(zip_bytes.clone()),
    ]);
    let asset = test_asset(ManagedTool::Deno, port);
    let (events, sink) = recorder();
    let installed = run_install(
        ManagedTool::Deno,
        &asset,
        &bin,
        port,
        &sink,
        &InstallCancel::new(),
    )
    .await
    .unwrap();
    let paths = srv.join().unwrap();
    assert_eq!(paths[0], format!("/dl/{asset_name}.sha256sum"));
    assert_eq!(paths[1], format!("/dl/{asset_name}"));
    assert_eq!(installed, bin.join(deno_entry()));
    assert_eq!(std::fs::read(&installed).unwrap(), deno_body);
    assert!(temp_files(&bin).is_empty(), "{:?}", temp_files(&bin));
    assert!(events
        .lock()
        .unwrap()
        .contains(&ManagedInstallEvent::Phase {
            tool: ManagedTool::Deno,
            phase: ManagedInstallPhase::Extracting,
        }));

    let db = Db::connect_in_memory().unwrap();
    let resolver = YtDlpResolver::new(None).with_managed_bin_dir(Some(bin.clone()));
    assert_eq!(
        resolver.resolve_deno_sync(&db),
        Some(ResolvedDeno {
            path: installed.clone(),
            source: crate::yt::DenoSource::Managed,
        })
    );
    assert_eq!(resolver.js_runtime_deno(&db).await, Some(installed.clone()));
    assert_eq!(
        crate::yt::js_runtime_args(resolver.js_runtime_deno_sync(&db).as_deref()),
        vec![
            "--js-runtimes".to_string(),
            format!("deno:{}", installed.display())
        ]
    );

    let deps = crate::deps::collect_deps_status(&db, &resolver).await;
    assert_eq!(deps[2].name, "deno");
    if cfg!(unix) {
        assert!(deps[2].detected);
        assert_eq!(deps[2].path, Some(installed.display().to_string()));
        assert_eq!(deps[2].version.as_deref(), Some("deno 9.9.9"));
    }

    // deno.path > 管理下
    let custom = dir.path().join("custom").join(deno_entry());
    db.setting_set(SETTING_DENO_PATH, &custom.to_string_lossy())
        .unwrap();
    let resolved = resolver.resolve_deno_sync(&db).unwrap();
    assert_eq!(resolved.source, crate::yt::DenoSource::Setting);
    assert_eq!(resolved.path, custom);
    assert_eq!(resolver.js_runtime_deno_sync(&db), Some(custom));
}

/// DB-MI-13: deno ZIP が多重エントリなら SHA-256 一致でも配置しない（一時ファイルも残さない）。
#[tokio::test]
async fn install_deno_rejects_archive_with_extra_entries() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let zip_bytes = make_zip(&[(&deno_entry(), b"deno"), ("evil.dll", b"x")]);
    let asset_name = deno_asset_name().unwrap();
    let checksum = format!("{}  {asset_name}\n", sha256_hex(&zip_bytes));
    let (port, srv) = spawn_mock(vec![Mock::Ok(checksum.into_bytes()), Mock::Ok(zip_bytes)]);
    let asset = test_asset(ManagedTool::Deno, port);
    let (_events, sink) = recorder();
    let err = run_install(
        ManagedTool::Deno,
        &asset,
        &bin,
        port,
        &sink,
        &InstallCancel::new(),
    )
    .await
    .unwrap_err();
    let _ = srv.join();
    assert!(
        matches!(err, ManagedInstallError::UnexpectedArchiveEntry(_)),
        "{err:?}"
    );
    assert!(temp_files(&bin).is_empty(), "{:?}", temp_files(&bin));
    assert!(!ManagedTool::Deno.installed_path(&bin).exists());
}

#[cfg(windows)]
/// DB-MI-14: 配置先が他プロセスにロックされている（Windows の共有違反）場合は
/// 一時ファイルを削除して `ReplaceBusy` を返し、既存ファイルを変更しない。
#[test]
fn install_verified_file_reports_busy_and_removes_temp() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("yt-dlp.exe");
    std::fs::write(&dest, b"old").unwrap();
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&dest)
        .unwrap();
    let temp = new_temp_path(dir.path(), ManagedTool::YtDlp, "part");
    std::fs::write(&temp, b"new").unwrap();
    let err = install_verified_file(
        TempFileGuard::new(temp.clone()),
        &dest,
        &RunCancel::from_external(&InstallCancel::new()),
    )
    .unwrap_err();
    assert!(
        matches!(err, ManagedInstallError::ReplaceBusy { .. }),
        "{err:?}"
    );
    assert!(!temp.exists());
    drop(locked);
    assert_eq!(std::fs::read(&dest).unwrap(), b"old");

    // ロック解除後は置換できる
    std::fs::write(&temp, b"new").unwrap();
    install_verified_file(
        TempFileGuard::new(temp.clone()),
        &dest,
        &RunCancel::from_external(&InstallCancel::new()),
    )
    .unwrap();
    assert!(!temp.exists());
    assert_eq!(std::fs::read(&dest).unwrap(), b"new");
}

/// DB-MI-15: 前回の異常終了で残った同ツールの一時ファイルだけを掃除する。
#[test]
fn remove_stale_temp_files_only_touches_same_tool_temps() {
    let dir = tempfile::tempdir().unwrap();
    let ytdlp_temp = new_temp_path(dir.path(), ManagedTool::YtDlp, "part");
    let deno_temp = new_temp_path(dir.path(), ManagedTool::Deno, "part");
    let installed = ManagedTool::YtDlp.installed_path(dir.path());
    for p in [&ytdlp_temp, &deno_temp, &installed] {
        std::fs::write(p, b"x").unwrap();
    }
    remove_stale_temp_files(dir.path(), ManagedTool::YtDlp);
    assert!(!ytdlp_temp.exists());
    assert!(deno_temp.exists());
    assert!(installed.exists());
}

// ---------------------------------------------------------------------------
// 管理ディレクトリ解決
// ---------------------------------------------------------------------------

/// DB-MI-16: 管理ディレクトリは `YB_PERF_DATA_DIR`（perf 有効時）・`YB_DATA_DIR` で隔離し、
/// 通常は `LOCALAPPDATA\io.github.tkg-tamagohan.yt-browser\bin`、未設定時は `data_dir\bin` とする。
#[test]
fn managed_bin_dir_from_isolates_dev_and_perf_runs() {
    let data_dir = Path::new(r"C:\Users\dev\AppData\Roaming\io.github.tkg-tamagohan.yt-browser");
    let local = OsStr::new(r"C:\Users\dev\AppData\Local");
    let custom = OsStr::new(r"D:\yb-dev");
    let perf = OsStr::new(r"D:\yb-perf");

    assert_eq!(
        managed_bin_dir_from(false, None, None, Some(local), data_dir),
        Path::new(r"C:\Users\dev\AppData\Local")
            .join("io.github.tkg-tamagohan.yt-browser")
            .join("bin")
    );
    assert_eq!(
        managed_bin_dir_from(false, None, Some(custom), Some(local), data_dir),
        Path::new(r"D:\yb-dev").join("bin")
    );
    assert_eq!(
        managed_bin_dir_from(true, Some(perf), Some(custom), Some(local), data_dir),
        Path::new(r"D:\yb-perf").join("bin")
    );
    // perf 無効なら YB_PERF_DATA_DIR は無視する
    assert_eq!(
        managed_bin_dir_from(false, Some(perf), None, Some(local), data_dir),
        Path::new(r"C:\Users\dev\AppData\Local")
            .join(APP_IDENTIFIER)
            .join("bin")
    );
    // 空文字は未設定扱い
    assert_eq!(
        managed_bin_dir_from(
            true,
            Some(OsStr::new("")),
            Some(OsStr::new("")),
            None,
            data_dir
        ),
        data_dir.join("bin")
    );
    assert_eq!(
        managed_bin_dir_from(false, None, None, Some(OsStr::new("")), data_dir),
        data_dir.join("bin")
    );
    assert_eq!(APP_IDENTIFIER, "io.github.tkg-tamagohan.yt-browser");
}

/// DB-MI-18: 公開 API の future は `Send` で、上位層のマルチスレッドランタイムへそのまま spawn できる。
#[test]
fn install_managed_tool_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    let http = HttpClients::new().unwrap();
    let cancel = InstallCancel::new();
    let on_event = |_: ManagedInstallEvent| {};
    let dir = PathBuf::from("unused-bin-dir");
    let fut = install_managed_tool(&http, ManagedTool::YtDlp, &dir, &on_event, &cancel);
    assert_send(&fut);
    drop(fut);
}

/// DB-MI-17: 設定由来の deno を `.cmd` スタブで起動し、`probe_deno` が解決パスとバージョンを返す。
/// 未解決・起動不能は未検出とする。
#[tokio::test]
async fn probe_deno_reports_resolved_path_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let data_path = dir.path().join("version.txt");
    std::fs::write(&data_path, "deno 2.5.0 (stable, release, x86_64)\nv8 13\n").unwrap();
    #[cfg(windows)]
    let stub = {
        let p = dir.path().join("deno-stub.cmd");
        std::fs::write(
            &p,
            format!("@echo off\r\ntype \"{}\"\r\n", data_path.display()),
        )
        .unwrap();
        p
    };
    #[cfg(not(windows))]
    let stub = {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join("deno-stub.sh");
        std::fs::write(&p, format!("#!/bin/sh\ncat \"{}\"\n", data_path.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let resolved = ResolvedDeno {
        path: stub.clone(),
        source: crate::yt::DenoSource::Setting,
    };
    let st = crate::deps::probe_deno(Some(&resolved)).await;
    assert!(st.detected);
    assert_eq!(st.name, "deno");
    assert_eq!(st.path, Some(stub.display().to_string()));
    assert_eq!(st.version.as_deref(), Some("deno 2.5.0"));

    let none = crate::deps::probe_deno(None).await;
    assert!(!none.detected && none.path.is_none());
    let missing = ResolvedDeno {
        path: dir.path().join("missing-deno.exe"),
        source: crate::yt::DenoSource::Managed,
    };
    assert!(!crate::deps::probe_deno(Some(&missing)).await.detected);
}

/// ストール応答（ヘッダ未応答または本文途中停止）を返すローカルモックサーバー。
enum StallMode {
    /// リクエスト受信後に応答ヘッダを送らず停止する。
    BeforeHeaders,
    /// 200 ヘッダと先頭バイトを送った後に停止する。
    MidBody { declared: usize, prefix: Vec<u8> },
}

fn spawn_stall_mock(
    responses: Vec<Mock>,
    stall_mode: StallMode,
) -> (
    u16,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
    JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let accept_one = || -> Option<std::net::TcpStream> {
            loop {
                match listener.accept() {
                    Ok((s, _)) => return Some(s),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return None,
                }
            }
        };
        let read_req = |stream: &mut std::net::TcpStream| {
            let mut req = Vec::new();
            let mut buf = [0u8; 2048];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
        };
        for resp in responses {
            let Some(mut stream) = accept_one() else {
                return;
            };
            stream.set_nonblocking(false).unwrap();
            read_req(&mut stream);
            let _ = stream.write_all(&render(&resp));
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let Some(mut stream) = accept_one() else {
            return;
        };
        stream.set_nonblocking(false).unwrap();
        read_req(&mut stream);
        if let StallMode::MidBody { declared, prefix } = stall_mode {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&prefix);
            let _ = stream.flush();
        }
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });
    (port, entered_rx, release_tx, handle)
}

/// DB-MI-19: ヘッダ応答前ストールおよび本文途中ストール（チェックサム・本体）で
/// `InstallCancel::cancel()` が 2 秒以内に HTTP 受信を起床させて `Cancelled` を返し、
/// 一時ファイル削除と `InProgressGuard` 解放により直後の再実行が `AlreadyInProgress` にならないこと。
#[tokio::test]
async fn cancel_wakes_stalled_header_and_body_reads_immediately() {
    let payload = b"fake-ytdlp-ok".to_vec();
    let checksum_ok = format!(
        "{}  {}\n",
        sha256_hex(&payload),
        test_asset(ManagedTool::YtDlp, 1).asset_name
    );

    let cases = [
        ("header_stall", vec![], StallMode::BeforeHeaders),
        (
            "checksum_body_stall",
            vec![],
            StallMode::MidBody {
                declared: 1024,
                prefix: b"abcd".to_vec(),
            },
        ),
        (
            "binary_body_stall",
            vec![Mock::Ok(checksum_ok.into_bytes())],
            StallMode::MidBody {
                declared: 4096,
                prefix: b"partial-body".to_vec(),
            },
        ),
    ];

    for (name, prefix_resps, stall_mode) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (port, entered_rx, release_tx, srv) = spawn_stall_mock(prefix_resps, stall_mode);
        let asset = test_asset(ManagedTool::YtDlp, port);
        let dest = ManagedTool::YtDlp.installed_path(dir.path());
        let cancel = InstallCancel::new();
        let cancel_task = cancel.clone();
        let dir_path = dir.path().to_path_buf();
        let asset_task = asset.clone();
        let handle = tokio::spawn(async move {
            let http = HttpClients::new().unwrap();
            let on_event = |_: ManagedInstallEvent| {};
            install_with_config(
                &http,
                ManagedTool::YtDlp,
                &asset_task,
                &dir_path,
                UrlPolicy::LoopbackTestOnly { allowed_port: port },
                FetchLimits {
                    max_redirects: 3,
                    checksum_timeout: Duration::from_secs(30),
                    binary_timeout: Duration::from_secs(30),
                },
                &on_event,
                &cancel_task,
            )
            .await
        });

        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("stall mock entered")
        })
        .await
        .unwrap();

        let started = Instant::now();
        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap_or_else(|_| panic!("{name}: キャンセル後 2 秒以内に終了すること"))
            .unwrap();
        assert!(
            matches!(res, Err(ManagedInstallError::Cancelled)),
            "{name}: {res:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{name}: キャンセル起床が遅い: {:?}",
            started.elapsed()
        );
        assert!(
            temp_files(dir.path()).is_empty(),
            "{name}: 一時ファイル残留"
        );
        assert!(!dest.exists(), "{name}: 配置先が作成されてはならない");

        // 解放確認: モック接続を閉じる前に排他ロックが解放済みで再取得できること
        drop(InProgressGuard::acquire(&dest).unwrap_or_else(|e| {
            panic!("{name}: キャンセル直後に AlreadyInProgress 等になった: {e}")
        }));

        let _ = release_tx.send(());
        srv.join().unwrap();

        // 再実行でも AlreadyInProgress にならず完走できること
        let (ok_port, ok_srv) = spawn_mock(vec![
            Mock::Ok(
                format!(
                    "{}  {}\n",
                    sha256_hex(&payload),
                    test_asset(ManagedTool::YtDlp, 1).asset_name
                )
                .into_bytes(),
            ),
            Mock::Ok(payload.clone()),
        ]);
        let ok_asset = test_asset(ManagedTool::YtDlp, ok_port);
        let (_, on_event) = recorder();
        let retry_res = run_install(
            ManagedTool::YtDlp,
            &ok_asset,
            dir.path(),
            ok_port,
            &on_event,
            &InstallCancel::new(),
        )
        .await;
        assert!(
            retry_res.is_ok(),
            "{name}: 再実行が成功すること: {retry_res:?}"
        );
        ok_srv.join().unwrap();
    }
}

/// DB-MI-20: `extract_single_entry` は武装した `TempFileGuard` を返し（破棄で `.part` 削除）、
/// `install_verified_file` は `rename` 直前に中断を検知して一時ファイルを削除し配置先を変更しないこと。
/// また Future 破棄後も `spawn_blocking` 終了まで `InProgressGuard` が保持され、
/// 呼び出し元 `InstallCancel` を汚染せず一時ファイルも残留しないこと。
#[tokio::test]
async fn drop_during_extract_keeps_guard_and_cleans_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("a.zip");
    std::fs::write(&zip_path, make_zip(&[(&deno_entry(), b"deno-bin")])).unwrap();
    let out = dir.path().join("extracted.part");

    // 1. 戻り値 TempFileGuard を drop すると展開済み一時ファイルが削除される
    let guard = extract_single_entry(
        &zip_path,
        &deno_entry(),
        &out,
        4096,
        &RunCancel::from_external(&InstallCancel::new()),
    )
    .unwrap();
    assert!(out.exists());
    drop(guard);
    assert!(!out.exists());

    // 2. install_verified_file は rename 直前にキャンセルを検知し配置先を守って一時ファイルを削除する
    let dest = dir.path().join("deno.exe");
    std::fs::write(&dest, b"existing").unwrap();
    let temp = dir.path().join("pending.part");
    std::fs::write(&temp, b"new-content").unwrap();
    let cancelled = InstallCancel::new();
    cancelled.cancel();
    let err = install_verified_file(
        TempFileGuard::new(temp.clone()),
        &dest,
        &RunCancel::from_external(&cancelled),
    )
    .unwrap_err();
    assert!(matches!(err, ManagedInstallError::Cancelled), "{err:?}");
    assert!(!temp.exists());
    assert_eq!(std::fs::read(&dest).unwrap(), b"existing");

    // 3. 展開タスク実行中に Future が破棄されても、ブロッキング処理終了まで排他が保持され
    //    終了時に一時ファイルと排他が解放される（決定論的検証）
    let guarded_dest = ManagedTool::Deno.installed_path(dir.path());
    let in_progress = Arc::new(InProgressGuard::acquire(&guarded_dest).unwrap());
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let (run_cancel, drop_guard) = RunCancel::new(&InstallCancel::new());
    let ext_cancel = run_cancel.external.clone();
    let cancel_in_task = run_cancel.clone();
    let in_progress_task = Arc::clone(&in_progress);
    let blocking = tokio::task::spawn_blocking(move || {
        let _in_progress = in_progress_task;
        let _ = started_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        assert!(cancel_in_task.is_cancelled());
    });
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    drop(in_progress);
    drop(drop_guard);
    assert!(
        !ext_cancel.is_cancelled(),
        "内部破棄ガードは呼び出し元の InstallCancel を汚染しないこと"
    );
    assert!(
        matches!(
            InProgressGuard::acquire(&guarded_dest),
            Err(ManagedInstallError::AlreadyInProgress(_))
        ),
        "ブロッキング終了前は排他が維持されること"
    );
    let _ = release_tx.send(());
    blocking.await.unwrap();
    drop(
        InProgressGuard::acquire(&guarded_dest).expect("ブロッキング終了後に排他が解放されること"),
    );

    // 4. install_with_config の Extracting 到達直後に Future を破棄しても
    //    外部 InstallCancel を汚さず、配置先未作成・一時ファイル残留ゼロ・排他解放済みになる
    let install_dir = tempfile::tempdir().unwrap();
    let big_payload = vec![0u8; 8 * 1024 * 1024];
    let zip_bytes = make_zip(&[(&deno_entry(), &big_payload)]);
    let deno_asset_name = test_asset(ManagedTool::Deno, 1).asset_name;
    let checksum = format!("{}  {}\n", sha256_hex(&zip_bytes), deno_asset_name);
    let (port, srv) = spawn_mock(vec![Mock::Ok(checksum.into_bytes()), Mock::Ok(zip_bytes)]);
    let asset = test_asset(ManagedTool::Deno, port);
    let http = HttpClients::new().unwrap();
    let external_cancel = InstallCancel::new();
    let extracting = Arc::new(tokio::sync::Notify::new());
    let extracting_cb = Arc::clone(&extracting);
    let on_event = move |ev: ManagedInstallEvent| {
        if matches!(
            ev,
            ManagedInstallEvent::Phase {
                phase: ManagedInstallPhase::Extracting,
                ..
            }
        ) {
            extracting_cb.notify_one();
        }
    };
    {
        let fut = install_with_config(
            &http,
            ManagedTool::Deno,
            &asset,
            install_dir.path(),
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            test_limits(),
            &on_event,
            &external_cancel,
        );
        tokio::pin!(fut);
        tokio::select! {
            biased;
            _ = extracting.notified() => {
                // Extracting 進入直後に Future を破棄する
            }
            res = &mut fut => panic!("Extracting 通知前に完了した: {res:?}"),
        }
    }
    assert!(
        !external_cancel.is_cancelled(),
        "Future 破棄で呼び出し元 InstallCancel が汚染されないこと"
    );
    srv.join().unwrap();

    let deno_dest = ManagedTool::Deno.installed_path(install_dir.path());
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if InProgressGuard::acquire(&deno_dest).is_ok() {
            break;
        }
        assert!(
            Instant::now() < settle_deadline,
            "ブロッキング終了後に排他が解放されること"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!deno_dest.exists(), "破棄後に配置先が作られてはならない");
    assert!(
        temp_files(install_dir.path()).is_empty(),
        "破棄後に .part / .zip.part が残留してはならない: {:?}",
        temp_files(install_dir.path())
    );
}
